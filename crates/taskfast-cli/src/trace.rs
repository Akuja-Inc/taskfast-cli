// SPDX-License-Identifier: MIT
//! CLI-native JSONL command trace (gh#85).
//!
//! Appends one JSON line per invocation to a per-agent, per-day file under
//! `traces/` (next to `config.json`, override with `TASKFAST_TRACE_DIR`). The
//! line's `corr` is the server `x-request-id`, the join key back to
//! `mix taskfast.trace <task_id>`.
//!
//! **Redaction is the whole point.** The CLI holds keystores, wallet passwords
//! and signed payloads, so the record is a strict *allowlist*: subcommand path
//! (never flag values), the server correlation id, response-derived ids, the
//! exit class, and a stable error category. A failed `task submit` can record
//! the parsed request UUID and the fixed `completion_criteria_not_met` reason
//! when the completion check refuses the delivery. No message or evidence is
//! recorded. Exit 8 means the delivery was accepted but the CLI could not
//! confirm that the review clock started.
//!
//! Writing is best-effort: any failure is logged at debug and swallowed so the
//! trace can never change a command's outcome.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use alloy_primitives::B256;
use serde::Serialize;

use crate::cmd::CmdResult;

const TRACE_DIR_ENV: &str = "TASKFAST_TRACE_DIR";
const TRACE_TOGGLE_ENV: &str = "TASKFAST_TRACE";
const AGENT_ENV: &str = "TASKFAST_AGENT";

/// One redaction-safe trace line. Field order mirrors the AgentTrace
/// vocabulary so server- and CLI-emitted lines align.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct TraceRecord {
    /// RFC3339 with millis, e.g. `2026-06-29T00:00:00.000Z`.
    pub at: String,
    pub agent: String,
    /// Subcommand path only (e.g. `escrow sign`). Never argument values.
    pub op: String,
    /// Always `cli` for CLI-native lines (`http` is the server's vocabulary).
    pub kind: &'static str,
    /// Server `x-request-id`; absent on purely local commands / transport fail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escrow_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<String>,
    pub exit: i32,
    pub ok: bool,
    /// Stable error category from `CmdError::code()` (a fixed set of static
    /// strings). Never a message — messages may echo user input.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'static str>,
}

#[derive(Default)]
#[doc = "Allowlisted facts from one task submit invocation."]
pub struct SubmitTrace {
    pub(crate) task_id: Option<uuid::Uuid>,
    pub(crate) refused: bool,
}

impl SubmitTrace {
    #[doc = "Retain a parsed task ID before dispatch, when no refusal is possible."]
    pub fn pending(task_id: Option<uuid::Uuid>) -> Self {
        Self {
            task_id,
            refused: false,
        }
    }
}

#[derive(Serialize)]
struct TraceLine {
    #[serde(flatten)]
    record: TraceRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

/// Walk clap's matched subcommand names into a space-joined path. This reads
/// only subcommand *names*, never argument values — that is the redaction
/// guarantee for `op`: `escrow sign --wallet-password X` yields `escrow sign`.
pub fn subcommand_path(matches: &clap::ArgMatches) -> String {
    let mut parts = Vec::new();
    let mut cur = matches;
    while let Some((name, sub)) = cur.subcommand() {
        parts.push(name);
        cur = sub;
    }
    parts.join(" ")
}

/// Whether tracing is on. On by default; `--no-trace` or `TASKFAST_TRACE` in
/// {0,false,off,no} turns it off.
pub fn enabled(no_trace_flag: bool) -> bool {
    !no_trace_flag && toggle_from_env(std::env::var(TRACE_TOGGLE_ENV).ok().as_deref())
}

fn toggle_from_env(value: Option<&str>) -> bool {
    match value {
        Some(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        None => true,
    }
}

/// Secrets that no correlation id may carry to stdout or the trace.
static WITHHELD: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Drop a correlation id that contains `secret` (lowercase hex), in any case.
pub(crate) fn withhold_from_corr(secret: String) {
    let mut withheld = WITHHELD.lock().unwrap_or_else(PoisonError::into_inner);
    withheld.push(secret);
}

/// Take the last-captured server correlation id (`x-request-id`), if any.
/// Consumes it — the caller must take it exactly once per invocation and
/// share the value between the trace line and the stdout envelope (gh#91),
/// since a second take always sees `None`.
pub fn take_corr() -> Option<String> {
    taskfast_client::take_last_corr().filter(|id| {
        let withheld = WITHHELD.lock().unwrap_or_else(PoisonError::into_inner);
        let id = id.to_ascii_lowercase();
        !withheld.iter().any(|secret| id.contains(secret))
    })
}

/// Emit a trace line for one invocation. Best-effort: never propagates errors.
pub fn emit(
    config_path: &Path,
    agent_id: Option<&str>,
    op: &str,
    result: &CmdResult,
    corr: Option<&str>,
) {
    emit_reporting(config_path, agent_id, op, result, corr, true);
}

/// Like [`emit`], but when `quiet` is false a refused default trace location
/// prints one warning on stderr telling the user how to restore tracing.
pub fn emit_reporting(
    config_path: &Path,
    agent_id: Option<&str>,
    op: &str,
    result: &CmdResult,
    corr: Option<&str>,
    quiet: bool,
) {
    emit_reporting_with_submit(
        config_path,
        agent_id,
        op,
        result,
        corr,
        quiet,
        &SubmitTrace::default(),
    );
}

#[doc = "Emit a trace line, including allowlisted submit facts on a failed task submit."]
pub fn emit_reporting_with_submit(
    config_path: &Path,
    agent_id: Option<&str>,
    op: &str,
    result: &CmdResult,
    corr: Option<&str>,
    quiet: bool,
    submit: &SubmitTrace,
) {
    let Err(e) = try_emit(config_path, agent_id, op, result, corr, submit) else {
        return;
    };
    tracing::debug!(error = %e, "cli trace write failed (ignored)");
    if quiet || e.kind() != std::io::ErrorKind::PermissionDenied {
        return;
    }
    let _ = writeln!(
        std::io::stderr(),
        "warning: trace not written: {e}. Existing traces are kept. Check that the directory and file are owned by you, not writable by group or others, and not symlinks."
    );
}

fn try_emit(
    config_path: &Path,
    agent_id: Option<&str>,
    op: &str,
    result: &CmdResult,
    corr: Option<&str>,
    submit: &SubmitTrace,
) -> std::io::Result<()> {
    let now = jiff::Timestamp::now();
    let agent = resolve_agent(std::env::var(AGENT_ENV).ok().as_deref(), agent_id);
    let mut record = build_record(
        now.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        agent.clone(),
        op,
        corr.map(str::to_string),
        result,
    );

    let mut reason = None;
    if op == "task submit" && !record.ok {
        record.task_id = submit.task_id.map(|id| id.to_string());
        reason = submit.refused.then_some("completion_criteria_not_met");
    }
    let line = serde_json::to_string(&TraceLine { record, reason })
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let file_name = format!(
        "trace-{}-{}.jsonl",
        sanitize(&agent),
        now.strftime("%Y-%m-%d")
    );
    let env_dir = std::env::var(TRACE_DIR_ENV).ok();
    let dir = match select_sink(config_path, env_dir.as_deref()) {
        Sink::None => return Ok(()),
        Sink::Config => {
            return crate::state_store::StateStore::from_config_path(config_path)
                .append_trace_line(&file_name, &line);
        }
        Sink::Override(dir) => dir,
    };
    let mut line = line;
    line.push('\n');
    let at = |path: &Path| {
        let shown = path.display().to_string();
        move |e: std::io::Error| std::io::Error::new(e.kind(), format!("{shown}: {e}"))
    };
    std::fs::create_dir_all(&dir).map_err(at(&dir))?;
    let file = dir.join(file_name);
    let at_file = at(&file);
    // O_APPEND makes a single write(2) atomic across processes (the line is
    // ~200 B, well under PIPE_BUF = 4096). `write_all` could split into several
    // write(2)s on a short write and interleave with a concurrent agent, so we
    // issue exactly one write and treat a short write as an error — swallowed
    // by `emit`, since the trace is best-effort.
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(&at_file)?;
    let written = f.write(line.as_bytes()).map_err(&at_file)?;
    if written != line.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "short trace append; dropped to preserve line atomicity",
        ));
    }
    Ok(())
}

fn build_record(
    at: String,
    agent: String,
    op: &str,
    corr: Option<String>,
    result: &CmdResult,
) -> TraceRecord {
    let (exit, ok, error, data) = match result {
        Ok(env) => (0, true, None, env.data.as_ref()),
        Err(e) => (e.exit_code() as i32, false, Some(e.code()), None),
    };
    TraceRecord {
        at,
        agent,
        op: op.to_string(),
        kind: "cli",
        corr,
        task_id: id_from(data, "task_id"),
        bid_id: id_from(data, "bid_id"),
        escrow_id: id_from(data, "escrow_id"),
        tx_hash: tx_hash_from(data),
        exit,
        ok,
        error,
    }
}

/// Pull a top-level string id out of a success envelope's `data`. Only the
/// allowlisted keys are ever read — arbitrary response fields never leak.
fn id_from(data: Option<&serde_json::Value>, key: &str) -> Option<String> {
    data?.get(key)?.as_str().map(str::to_string)
}

#[doc = "Extract a validated 32-byte hash. Envelope keys do not make their values safe to trace."]
fn tx_hash_from(data: Option<&serde_json::Value>) -> Option<String> {
    let obj = data?.as_object()?;
    let parse = |value: &serde_json::Value| value.as_str()?.parse::<B256>().ok();
    obj.get("tx_hash")
        .and_then(parse)
        .or_else(|| {
            obj.iter()
                .filter(|(key, _)| key.ends_with("tx_hash"))
                .find_map(|(_, value)| parse(value))
        })
        .map(|hash| format!("{hash:#x}"))
}

#[derive(Debug, PartialEq, Eq)]
enum Sink {
    None,
    Config,
    Override(PathBuf),
}

fn select_sink(config_path: &Path, env_override: Option<&str>) -> Sink {
    if let Some(dir) = env_override.filter(|d| !d.is_empty()) {
        return Sink::Override(PathBuf::from(dir));
    }
    if crate::state_store::StateStore::from_config_path(config_path).is_ephemeral() {
        Sink::None
    } else {
        Sink::Config
    }
}

fn resolve_agent(env_agent: Option<&str>, agent_id: Option<&str>) -> String {
    env_agent
        .filter(|s| !s.is_empty())
        .or(agent_id.filter(|s| !s.is_empty()))
        .unwrap_or("unknown")
        .to_string()
}

/// Filesystem-safe label for the trace filename (the `agent` field stays raw).
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::CmdError;
    use crate::envelope::Envelope;
    use crate::Environment;
    use serde_json::json;

    fn ok_envelope(data: serde_json::Value) -> Envelope {
        Envelope::success(Environment::Staging, false, data)
    }

    #[test]
    fn tx_hash_matches_prefixed_keys() {
        // Commands surface the hash under varied keys; all must populate it.
        let hash = format!("0x{}", "fe".repeat(32));
        let approval = format!("0x{}", "ab".repeat(32));
        let data = json!({ "submission_fee_tx_hash": hash });
        assert_eq!(tx_hash_from(Some(&data)).as_deref(), Some(hash.as_str()));
        // The canonical key wins when both are present.
        let data = json!({ "tx_hash": hash, "approval_tx_hash": approval });
        assert_eq!(tx_hash_from(Some(&data)).as_deref(), Some(hash.as_str()));
        assert_eq!(tx_hash_from(Some(&json!({ "other": 1 }))), None);
    }

    #[test]
    fn tx_hash_trace_discards_invalid_envelope_strings() {
        let bad = format!("0x{}", "ab".repeat(35));
        let valid = format!("0x{}", "cd".repeat(32));
        assert!(
            tx_hash_from(Some(&json!({ "tx_hash": bad }))).is_none(),
            "trace accepted a non-hash"
        );
        assert!(
            tx_hash_from(Some(&json!({ "approval_tx_hash": bad }))).is_none(),
            "trace accepted a non-hash"
        );
        let with_fallback = json!({ "tx_hash": bad, "approval_tx_hash": valid });
        assert_eq!(
            tx_hash_from(Some(&with_fallback)).as_deref(),
            Some(valid.as_str())
        );
    }

    #[test]
    fn op_is_subcommand_path_without_flag_values() {
        let cmd = clap::Command::new("taskfast").subcommand(
            clap::Command::new("escrow").subcommand(
                clap::Command::new("sign")
                    .arg(clap::Arg::new("wallet-password").long("wallet-password")),
            ),
        );
        let matches =
            cmd.get_matches_from(["taskfast", "escrow", "sign", "--wallet-password", "hunter2"]);
        let op = subcommand_path(&matches);
        assert_eq!(op, "escrow sign");
        // Redaction: the secret value must not appear anywhere in `op`.
        assert!(!op.contains("hunter2"));
    }

    #[test]
    fn success_record_pulls_allowlisted_ids_only() {
        let hash = format!("0x{}", "de".repeat(32));
        let record = build_record(
            "2026-06-29T00:00:00.000Z".into(),
            "poster-1".into(),
            "post",
            Some("req-9".into()),
            &Ok(ok_envelope(json!({
                "task_id": "task_abc",
                "tx_hash": hash,
                "wallet_password": "should-never-appear",
                "api_key": "am_live_secret",
            }))),
        );
        assert_eq!(record.task_id.as_deref(), Some("task_abc"));
        assert_eq!(record.tx_hash.as_deref(), Some(hash.as_str()));
        assert_eq!(record.corr.as_deref(), Some("req-9"));
        assert!(record.ok);
        assert_eq!(record.exit, 0);
        assert_eq!(record.kind, "cli");

        // The serialized line must carry no non-allowlisted field, especially
        // not secret-looking ones present in the response data.
        let line = serde_json::to_string(&record).unwrap();
        assert!(!line.contains("wallet_password"));
        assert!(!line.contains("api_key"));
        assert!(!line.contains("am_live_secret"));
    }

    #[test]
    fn correlation_fields_keep_hashes_but_redact_long_hex_runs() {
        let hash = format!("0x{}", "da".repeat(32));
        let digits = "aBc".repeat(22);
        let corr = format!("ref:{hash}; 0X{digits} / {digits} / end");
        let record = build_record(
            "2026-06-29T00:00:00.000Z".into(),
            "poster-1".into(),
            "fee submit-draft",
            Some(corr),
            &Ok(ok_envelope(json!({"submission_fee_tx_hash": hash}))),
        );
        assert!(
            record.corr == Some(format!("ref:{hash}; [redacted] / [redacted] / end")),
            "only long hex must be redacted"
        );
        assert_eq!(record.tx_hash, Some(hash));
    }

    #[test]
    fn error_record_uses_stable_category_not_message() {
        let err = CmdError::Auth("token rejected for user@example.com".into());
        let code = err.code();
        let exit = err.exit_code() as i32;
        let record = build_record(
            "2026-06-29T00:00:00.000Z".into(),
            "poster-1".into(),
            "me",
            None,
            &Err(err),
        );
        assert!(!record.ok);
        assert_eq!(record.exit, exit);
        assert_eq!(record.error, Some(code));
        // The free-form message (which could echo user input) must not leak.
        let line = serde_json::to_string(&record).unwrap();
        assert!(!line.contains("user@example.com"));
    }

    #[test]
    fn toggle_defaults_on_and_respects_opt_out() {
        assert!(toggle_from_env(None));
        assert!(toggle_from_env(Some("1")));
        assert!(toggle_from_env(Some("yes")));
        for off in ["0", "false", "off", "no", "OFF", " false "] {
            assert!(!toggle_from_env(Some(off)), "{off} should disable");
        }
        assert!(!enabled(true)); // --no-trace wins regardless of env
    }

    #[test]
    fn dir_and_agent_resolution() {
        assert_eq!(select_sink(Path::new("/dev/null"), None), Sink::None);
        assert_eq!(select_sink(Path::new("/dev/null"), Some("")), Sink::None);
        assert_eq!(
            select_sink(Path::new("/dev/null"), Some("/custom")),
            Sink::Override(PathBuf::from("/custom"))
        );
        assert_eq!(
            select_sink(Path::new(".taskfast/config.json"), None),
            Sink::Config
        );
        assert_eq!(resolve_agent(Some("env-agent"), Some("cfg")), "env-agent");
        assert_eq!(resolve_agent(None, Some("cfg-agent")), "cfg-agent");
        assert_eq!(resolve_agent(None, None), "unknown");
        assert_eq!(sanitize("agent/1:2"), "agent-1-2");
    }
}
