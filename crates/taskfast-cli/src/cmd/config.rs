// SPDX-License-Identifier: MIT
//! `taskfast config` — inspect / edit the project-local JSON config.
//!
//! Three operations, each shaped around the orchestrator JSON envelope:
//!
//! * `show` — dump the config with `api_key` redacted to its last 4 chars,
//!   and the `claim_token` of a `claim_url` likewise (gh#238: whoever opens
//!   that link and signs in becomes the agent's owner). `--reveal` prints
//!   the full values (e.g. for piping into an env var in a one-shot).
//! * `path` — print the resolved config path. Useful for `jq -r
//!   .data.path` in a shell wrapper that needs to mount the file.
//! * `set <key> <value>` — mutate a single field. Keys are allowlisted so
//!   a typo can't smuggle garbage into the JSON; values are type-checked
//!   against the field (enum for `environment`, path for
//!   `keystore_path`, etc.).
//!
//! `taskfast init` and future writers share the same `Config::save` path,
//! so edits from `set` interleave cleanly with a re-`init`.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use serde_json::json;

use super::{CmdError, CmdResult, Ctx};
use crate::config::Config;
use crate::envelope::Envelope;
use crate::Environment;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print the current config as JSON. `api_key` is redacted to
    /// `***<last4>`, and a `claim_url`'s `claim_token` likewise, unless
    /// `--reveal` is passed.
    Show(ShowArgs),
    /// Print the resolved config path (respects `--config` /
    /// `TASKFAST_CONFIG`).
    Path,
    /// Set a single field in the config file. Allowlisted keys only.
    Set(SetArgs),
    /// Drop legacy keys (`api_base`, `network`) and bump `schema_version`
    /// to the current value. Idempotent — no-op when nothing to migrate.
    Migrate,
}

#[derive(Debug, Args)]
pub struct ShowArgs {
    /// Print `api_key` and `claim_url` in full instead of the `***<last4>`
    /// redaction. Both are bearer credentials: the key acts as the agent,
    /// the claim link makes its opener the agent's owner. Consider piping
    /// to a file you `chmod 600` immediately rather than letting either
    /// sit in your shell history.
    #[arg(long)]
    pub reveal: bool,
}

#[derive(Debug, Args)]
pub struct SetArgs {
    /// Field name. One of: `environment`, `api_key`, `wallet_address`,
    /// `keystore_path`, `agent_id`, `webhook_url`, `webhook_secret_path`.
    pub key: String,
    /// New value. Pass `--unset` (below) or an empty string to clear.
    pub value: Option<String>,
    /// Clear the field (equivalent to passing an empty value).
    #[arg(long, conflicts_with = "value")]
    pub unset: bool,
}

// Dispatch is sync (no HTTP / no I/O await) but the signature matches the
// rest of the subcommands so `main.rs` can call `.await` uniformly.
#[allow(clippy::unused_async)]
pub async fn run(ctx: &Ctx, cmd: Command) -> CmdResult {
    match cmd {
        Command::Show(args) => show(ctx, args),
        Command::Path => Ok(path(ctx)),
        Command::Set(args) => set(ctx, args),
        Command::Migrate => migrate(ctx),
    }
}

fn show(ctx: &Ctx, args: ShowArgs) -> CmdResult {
    let cfg = Config::load(&ctx.config_path)?;
    let data = json!({
        "path": ctx.config_path.display().to_string(),
        "config": serialize_for_display(&cfg, args.reveal),
    });
    Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
}

fn path(ctx: &Ctx) -> Envelope {
    let data = json!({
        "path": ctx.config_path.display().to_string(),
        "exists": ctx.config_path.exists(),
    });
    Envelope::success(ctx.environment, ctx.dry_run, data)
}

fn set(ctx: &Ctx, args: SetArgs) -> CmdResult {
    let value = if args.unset {
        None
    } else {
        args.value
            .as_deref()
            .map(str::to_string)
            .filter(|s| !s.is_empty())
    };

    let clears_key = args.key == "api_key" && value.is_none();
    let _attempt = if clears_key && !ctx.dry_run {
        crate::state_store::StateStore::from_config_path(&ctx.config_path)
            .attempt_guard(&ctx.config_path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    CmdError::Usage(
                        "cannot clear api_key while `taskfast init` is minting for this config; wait for it to finish"
                            .into(),
                    )
                } else {
                    CmdError::Usage(format!("cannot clear api_key: {e}"))
                }
            })?
    } else {
        None
    };
    let (mut cfg, baseline) = Config::load_baselined(&ctx.config_path)?;
    cfg.ensure_writable(&ctx.config_path)?;

    let before = field_summary(&cfg, &args.key);
    apply_set(&mut cfg, &args.key, value.as_deref())?;
    let after = field_summary(&cfg, &args.key);

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "key": args.key,
                "before": before,
                "after": after,
                "written": false,
                "would_write": true,
                "path": ctx.config_path.display().to_string(),
            }),
        ));
    }

    let retired = if clears_key {
        retire_key_records(&ctx.config_path)?
    } else {
        Vec::new()
    };
    let paths: Vec<String> = retired.iter().map(|r| r.path().to_string()).collect();
    let written = match cfg.save_reporting(&ctx.config_path, baseline) {
        Ok(written) => written,
        Err(e) => {
            let left = restore_key_records(retired);
            if left.is_empty() {
                return Err(e.into());
            }
            return Err(CmdError::Config(crate::config::ConfigError::Io {
                path: ctx.config_path.clone(),
                source: std::io::Error::other(format!("{e}{left}")),
            }));
        }
    };
    let mut data = json!({
        "key": args.key,
        "before": before,
        "after": after,
        "written": written,
        "path": ctx.config_path.display().to_string(),
    });
    if !paths.is_empty() {
        data["retired"] = json!(paths);
    }
    Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
}

fn retire_key_records(
    config_path: &std::path::Path,
) -> Result<Vec<crate::state_store::Retired>, CmdError> {
    let found = crate::state_store::StateStore::from_config_path(config_path)
        .find_key_records(config_path)
        .map_err(|e| CmdError::Usage(format!("cannot clear api_key: {e}")))?;
    let mut retired: Vec<crate::state_store::Retired> = Vec::new();
    for record in found {
        match record.retire() {
            Ok(done) => retired.push(done),
            Err(e) => {
                let left = restore_key_records(retired);
                return Err(CmdError::Usage(format!("cannot clear api_key: {e}{left}")));
            }
        }
    }
    Ok(retired)
}

fn restore_key_records(retired: Vec<crate::state_store::Retired>) -> String {
    let stuck: Vec<String> = retired
        .into_iter()
        .filter_map(|r| {
            let at = r.path().to_string();
            r.restore().err().map(|e| format!("{at} ({e})"))
        })
        .collect();
    if stuck.is_empty() {
        String::new()
    } else {
        format!(
            "; these retired key records could not be restored: {}",
            stuck.join(", ")
        )
    }
}

/// `config migrate` — strip removed-at-v2 keys (`api_base`, `network`)
/// and re-save at the current schema version. Reads raw JSON to bypass
/// the `Config::load` legacy-fields hard error, which is the whole point
/// of this command. Idempotent.
fn migrate(ctx: &Ctx) -> CmdResult {
    let raw =
        Config::load_raw(&ctx.config_path).map_err(|e| CmdError::Usage(format!("config: {e}")))?;
    migrate_with(ctx, raw)
}

/// Migrate an already-read config (`None` = no file). `main` passes the input
/// it parsed at startup so a piped config is read once.
pub fn migrate_with(ctx: &Ctx, input: Option<crate::config::RawConfig>) -> CmdResult {
    let path = ctx.config_path.as_path();
    let Some((mut raw, bytes)) = input else {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "path": path.display().to_string(),
                "removed": Vec::<String>::new(),
                "written": false,
                "reason": "no_config_file",
            }),
        ));
    };
    let baseline = Some(bytes.clone());
    let mut removed: Vec<String> = Vec::new();
    if let Some(obj) = raw.as_object_mut() {
        for k in ["api_base", "network"] {
            if obj.remove(k).is_some() {
                removed.push(k.to_string());
            }
        }
    }
    let mut cfg: Config = serde_json::from_value(raw)
        .map_err(|e| CmdError::Usage(format!("re-parse migrated config: {e}")))?;
    if cfg.schema_version > crate::config::CURRENT_SCHEMA_VERSION {
        return Err(CmdError::Usage(format!(
            "config {} has schema_version {} but this CLI supports up to {}; upgrade taskfast instead of migrating",
            path.display(),
            cfg.schema_version,
            crate::config::CURRENT_SCHEMA_VERSION
        )));
    }
    let written = if ctx.dry_run {
        false
    } else if let Ok(mut fields) = serde_json::from_slice::<
        std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>,
    >(&bytes)
    {
        fields.remove("api_base");
        fields.remove("network");
        fields.insert(
            "schema_version".to_string(),
            serde_json::value::RawValue::from_string(
                crate::config::CURRENT_SCHEMA_VERSION.to_string(),
            )
            .map_err(|e| CmdError::Usage(format!("migrated config: {e}")))?,
        );
        let body = serde_json::to_vec_pretty(&fields)
            .map_err(|e| CmdError::Usage(format!("migrated config: {e}")))?;
        Config::save_body_reporting(&body, path, baseline)?
    } else {
        cfg.schema_version = crate::config::CURRENT_SCHEMA_VERSION;
        cfg.save_reporting(path, baseline)?
    };
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "path": path.display().to_string(),
            "removed": removed,
            "written": written,
            "schema_version": crate::config::CURRENT_SCHEMA_VERSION,
        }),
    ))
}

/// Supported field names for `config set`. Kept as a constant so the
/// error message lists exactly what's allowed without drifting from the
/// match arm below.
const ALLOWED_KEYS: &[&str] = &[
    "environment",
    "api_key",
    "wallet_address",
    "keystore_path",
    "agent_id",
    "webhook_url",
    "webhook_secret_path",
];

fn apply_set(cfg: &mut Config, key: &str, value: Option<&str>) -> Result<(), CmdError> {
    match key {
        "environment" => {
            let next = match value {
                None => None,
                Some(v) => Some(parse_environment(v)?),
            };
            if cfg.api_key.as_deref().is_some_and(|k| !k.is_empty()) {
                let from = cfg.environment.unwrap_or(super::DEFAULT_ENVIRONMENT);
                let to = next.unwrap_or(super::DEFAULT_ENVIRONMENT);
                if from != to {
                    let target = clap::ValueEnum::to_possible_value(&to).unwrap();
                    return Err(CmdError::Usage(format!(
                        "cannot change environment while an api_key is saved: the key is bound to the {} endpoint, and the server shows a minted key only once. To use {}, run `taskfast --config <new-dir>/.taskfast/config.json --env {} init` in a separate folder, after you unset TASKFAST_API_KEY, omit --api-key, and check that TASKFAST_ENV and TASKFAST_API point at {}. `taskfast config set api_key --unset` only discards the old key; this directory's events.cursor stays, so it is not a way to switch deployments",
                        from.as_str(),
                        to.as_str(),
                        target.get_name(),
                        to.as_str()
                    )));
                }
            }
            cfg.environment = next;
        }
        "api_key" => cfg.api_key = value.map(str::to_string),
        "wallet_address" => cfg.wallet_address = value.map(str::to_string),
        "keystore_path" => cfg.keystore_path = value.map(PathBuf::from),
        "agent_id" => cfg.agent_id = value.map(str::to_string),
        "webhook_url" => cfg.webhook_url = value.map(str::to_string),
        "webhook_secret_path" => cfg.webhook_secret_path = value.map(PathBuf::from),
        _ => {
            return Err(CmdError::Usage(format!(
                "unknown config key `{key}`; allowed: {}",
                ALLOWED_KEYS.join(", ")
            )));
        }
    }
    Ok(())
}

fn parse_environment(s: &str) -> Result<Environment, CmdError> {
    match s {
        "prod" | "production" => Ok(Environment::Prod),
        "staging" => Ok(Environment::Staging),
        "local" => Ok(Environment::Local),
        other => Err(CmdError::Usage(format!(
            "unknown environment `{other}`; expected prod | staging | local"
        ))),
    }
}

/// JSON projection of a single field — used by `set` to surface the
/// before/after diff. Uses [`serialize_for_display`] under the hood so
/// an `api_key` summary stays redacted.
fn field_summary(cfg: &Config, key: &str) -> serde_json::Value {
    let body = serialize_for_display(cfg, false);
    body.get(key).cloned().unwrap_or(serde_json::Value::Null)
}

fn serialize_for_display(cfg: &Config, reveal: bool) -> serde_json::Value {
    let mut v = serde_json::to_value(cfg).unwrap_or_else(|_| json!({}));
    if !reveal {
        if let Some(obj) = v.as_object_mut() {
            if let Some(key) = obj.get_mut("api_key") {
                if let Some(s) = key.as_str() {
                    *key = serde_json::Value::String(redact(s));
                }
            }
            // gh#238 review: the claim link is a bearer capability too —
            // whoever opens it, signs in and confirms becomes the agent's
            // owner — so pasting `config show` output must not hand the
            // agent over. Origin kept, token masked like the key.
            if let Some(url) = obj.get_mut("claim_url") {
                if let Some(s) = url.as_str() {
                    *url = serde_json::Value::String(redact_claim_url(s));
                }
            }
        }
    }
    v
}

/// `https://host/new/claim?claim_token=<token>&x=1` → the same URL with the
/// token's last 4 chars kept and the rest masked. Anything without a
/// `claim_token` query value is masked whole: this function never returns
/// an unmasked string it was given.
fn redact_claim_url(s: &str) -> String {
    let Ok(mut u) = url::Url::parse(s) else {
        return "***".to_string();
    };
    let mut pairs: Vec<(String, String)> = u
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if !pairs.iter().any(|(k, _)| k == "claim_token") {
        return "***".to_string();
    }
    for (k, v) in &mut pairs {
        if k == "claim_token" {
            *v = redact(v);
        }
    }
    u.query_pairs_mut().clear().extend_pairs(pairs);
    u.to_string()
}

/// Mask all but the last 4 chars: `am_live_abcd1234` → `***1234`. Short
/// strings (≤4 chars) are fully masked so we don't leak the whole key.
fn redact(s: &str) -> String {
    let n = s.chars().count();
    if n <= 4 {
        return "***".to_string();
    }
    let tail: String = s.chars().skip(n - 4).collect();
    format!("***{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ctx_with(path: PathBuf, dry_run: bool) -> Ctx {
        Ctx {
            api_key: None,
            environment: Environment::Local,
            api_base: None,
            config_path: path,
            dry_run,
            quiet: true,
            ..Default::default()
        }
    }

    #[test]
    fn redact_claim_url_masks_only_the_token_and_fails_closed() {
        assert_eq!(
            redact_claim_url("https://h/new/claim?claim_token=abcdefghijklmnop&x=1"),
            "https://h/new/claim?claim_token=***mnop&x=1"
        );
        // Short tokens are masked whole, like short keys.
        assert_eq!(
            redact_claim_url("https://h/new/claim?claim_token=ab"),
            "https://h/new/claim?claim_token=***"
        );
        // No token, or not a URL: nothing of the input comes back.
        assert_eq!(redact_claim_url("https://h/new/claim"), "***");
        assert_eq!(redact_claim_url("not a url"), "***");
    }

    #[test]
    fn redact_masks_all_but_last_4() {
        assert_eq!(redact("am_live_abcd1234"), "***1234");
        assert_eq!(redact("12345"), "***2345");
    }

    #[test]
    fn redact_short_strings_fully_masked() {
        assert_eq!(redact("abcd"), "***");
        assert_eq!(redact("xx"), "***");
        assert_eq!(redact(""), "***");
    }

    #[test]
    fn apply_set_unknown_key_errors_as_usage() {
        let mut cfg = Config::default();
        let err = apply_set(&mut cfg, "nope", Some("x")).unwrap_err();
        match err {
            CmdError::Usage(msg) => assert!(msg.contains("nope"), "{msg}"),
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn apply_set_environment_enum_is_validated() {
        let mut cfg = Config::default();
        assert!(apply_set(&mut cfg, "environment", Some("local")).is_ok());
        assert_eq!(cfg.environment, Some(Environment::Local));
        let err = apply_set(&mut cfg, "environment", Some("moon")).unwrap_err();
        assert!(matches!(err, CmdError::Usage(_)));
    }

    #[test]
    fn apply_set_empty_value_clears_field() {
        let mut cfg = Config {
            wallet_address: Some("0xabc".into()),
            ..Config::default()
        };
        apply_set(&mut cfg, "wallet_address", None).unwrap();
        assert!(cfg.wallet_address.is_none());
    }

    #[test]
    fn apply_set_rejects_removed_keys_with_migration_hint() {
        let mut cfg = Config::default();
        for key in ["api_base", "network"] {
            let err = apply_set(&mut cfg, key, Some("x")).unwrap_err();
            match err {
                CmdError::Usage(msg) => {
                    assert!(
                        msg.contains(key),
                        "error must name the rejected key {key}: {msg}"
                    );
                }
                other => panic!("expected Usage for {key}, got {other:?}"),
            }
        }
    }

    #[test]
    fn apply_set_keystore_path_accepts_path() {
        let mut cfg = Config::default();
        apply_set(&mut cfg, "keystore_path", Some("/tmp/k.json")).unwrap();
        assert_eq!(cfg.keystore_path, Some(PathBuf::from("/tmp/k.json")));
    }

    #[tokio::test]
    async fn show_redacts_api_key_by_default() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        Config {
            api_key: Some("am_live_secret0123".into()),
            ..Config::default()
        }
        .save(&path)
        .unwrap();

        let env = run(
            &ctx_with(path.clone(), false),
            Command::Show(ShowArgs { reveal: false }),
        )
        .await
        .unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["config"]["api_key"], "***0123");
    }

    #[tokio::test]
    async fn show_redacts_claim_token_by_default() {
        // gh#238 review: the claim link is a bearer capability; `config
        // show` output must not hand the agent to whoever reads it.
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        Config {
            api_key: Some("am_live_secret0123".into()),
            claim_url: Some(
                "https://staging.taskfast.app/new/claim?claim_token=abcdefghijklmnop&next=%2Fx"
                    .into(),
            ),
            ..Config::default()
        }
        .save(&path)
        .unwrap();

        let env = run(
            &ctx_with(path.clone(), false),
            Command::Show(ShowArgs { reveal: false }),
        )
        .await
        .unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(
            v["data"]["config"]["claim_url"],
            "https://staging.taskfast.app/new/claim?claim_token=***mnop&next=%2Fx"
        );
    }

    #[tokio::test]
    async fn show_reveal_prints_api_key_in_full() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        Config {
            api_key: Some("am_live_secret0123".into()),
            ..Config::default()
        }
        .save(&path)
        .unwrap();

        let env = run(
            &ctx_with(path, false),
            Command::Show(ShowArgs { reveal: true }),
        )
        .await
        .unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["config"]["api_key"], "am_live_secret0123");
    }

    #[tokio::test]
    async fn show_reveal_prints_claim_url_in_full() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        let full = "https://staging.taskfast.app/new/claim?claim_token=abcdefghijklmnop";
        Config {
            claim_url: Some(full.into()),
            ..Config::default()
        }
        .save(&path)
        .unwrap();

        let env = run(
            &ctx_with(path, false),
            Command::Show(ShowArgs { reveal: true }),
        )
        .await
        .unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["config"]["claim_url"], full);
    }

    #[tokio::test]
    async fn path_reports_existence() {
        let tmp = crate::state_store::private_tempdir();
        let missing = tmp.path().join("config.json");
        let env = run(&ctx_with(missing.clone(), false), Command::Path)
            .await
            .unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["exists"], false);

        Config::default().save(&missing).unwrap();
        let env = run(&ctx_with(missing, false), Command::Path).await.unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["exists"], true);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn set_through_a_stream_path_reports_written_false() {
        use std::os::fd::AsRawFd;
        let tmp = crate::state_store::private_tempdir();
        let file = tmp.path().join("config.json");
        std::fs::write(&file, r#"{"agent_id": "old"}"#).unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let open = std::fs::File::open(&file).unwrap();
        let path = PathBuf::from(format!("/dev/fd/{}", open.as_raw_fd()));

        let env = run(
            &ctx_with(path, false),
            Command::Set(SetArgs {
                key: "wallet_address".into(),
                value: Some("0xabc".into()),
                unset: false,
            }),
        )
        .await
        .unwrap();

        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["written"], false);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            r#"{"agent_id": "old"}"#
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn migrate_through_a_stream_path_reports_written_false() {
        use std::os::fd::AsRawFd;
        let tmp = crate::state_store::private_tempdir();
        let file = tmp.path().join("config.json");
        std::fs::write(&file, r#"{"schema_version": 1, "network": "mainnet"}"#).unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let open = std::fs::File::open(&file).unwrap();
        let path = PathBuf::from(format!("/dev/fd/{}", open.as_raw_fd()));

        let env = run(&ctx_with(path, false), Command::Migrate).await.unwrap();

        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["written"], false);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            r#"{"schema_version": 1, "network": "mainnet"}"#
        );
    }

    #[tokio::test]
    async fn set_writes_and_persists() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join(".taskfast").join("config.json");
        let env = run(
            &ctx_with(path.clone(), false),
            Command::Set(SetArgs {
                key: "wallet_address".into(),
                value: Some("0xabc".into()),
                unset: false,
            }),
        )
        .await
        .unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["written"], true);
        assert_eq!(v["data"]["after"], "0xabc");

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.wallet_address.as_deref(), Some("0xabc"));
    }

    #[tokio::test]
    async fn set_dry_run_does_not_persist() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join(".taskfast").join("config.json");
        let env = run(
            &ctx_with(path.clone(), true),
            Command::Set(SetArgs {
                key: "wallet_address".into(),
                value: Some("0xabc".into()),
                unset: false,
            }),
        )
        .await
        .unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["written"], false);
        assert_eq!(v["data"]["would_write"], true);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn set_unset_clears_the_field() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        Config {
            wallet_address: Some("0xabc".into()),
            ..Config::default()
        }
        .save(&path)
        .unwrap();

        run(
            &ctx_with(path.clone(), false),
            Command::Set(SetArgs {
                key: "wallet_address".into(),
                value: None,
                unset: true,
            }),
        )
        .await
        .unwrap();

        let loaded = Config::load(&path).unwrap();
        assert!(loaded.wallet_address.is_none());
    }

    #[tokio::test]
    async fn migrate_strips_legacy_keys_and_bumps_schema() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join(".taskfast").join("config.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(
            path.parent().unwrap(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let body = r#"{
            "schema_version": 1,
            "api_base": "https://api.taskfast.app",
            "network": "mainnet",
            "wallet_address": "0xabc"
        }"#;
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();

        let env = run(&ctx_with(path.clone(), false), Command::Migrate)
            .await
            .unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["written"], true);
        let removed: Vec<String> = serde_json::from_value(v["data"]["removed"].clone()).unwrap();
        assert!(removed.contains(&"api_base".to_string()));
        assert!(removed.contains(&"network".to_string()));

        // Post-migration `Config::load` must succeed (no legacy fields).
        let loaded = Config::load(&path).expect("post-migrate load succeeds");
        assert_eq!(loaded.wallet_address.as_deref(), Some("0xabc"));
    }

    #[tokio::test]
    async fn migrate_is_idempotent() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        Config {
            wallet_address: Some("0xabc".into()),
            ..Config::default()
        }
        .save(&path)
        .unwrap();

        let env = run(&ctx_with(path, false), Command::Migrate).await.unwrap();
        let v = serde_json::to_value(&env).unwrap();
        let removed: Vec<String> = serde_json::from_value(v["data"]["removed"].clone()).unwrap();
        assert!(removed.is_empty(), "nothing to remove on a clean config");
    }

    #[tokio::test]
    async fn migrate_no_config_file_is_noop() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("nonexistent.json");
        let env = run(&ctx_with(path, false), Command::Migrate).await.unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["written"], false);
        assert_eq!(v["data"]["reason"], "no_config_file");
    }

    #[tokio::test]
    async fn set_api_key_shows_redacted_after_in_envelope() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        let env = run(
            &ctx_with(path, false),
            Command::Set(SetArgs {
                key: "api_key".into(),
                value: Some("am_live_supersecret1234".into()),
                unset: false,
            }),
        )
        .await
        .unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["data"]["after"], "***1234");
    }

    async fn set_environment(
        path: &std::path::Path,
        value: &str,
    ) -> Result<crate::envelope::Envelope, CmdError> {
        run(
            &ctx_with(path.to_path_buf(), false),
            Command::Set(SetArgs {
                key: "environment".into(),
                value: Some(value.into()),
                unset: false,
            }),
        )
        .await
    }

    #[tokio::test]
    async fn set_environment_refuses_change_while_api_key_saved() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        Config {
            environment: Some(Environment::Prod),
            api_key: Some("am_live_secret0123".into()),
            ..Config::default()
        }
        .save(&path)
        .unwrap();

        let err = set_environment(&path, "staging").await.unwrap_err();
        match err {
            CmdError::Usage(msg) => {
                assert!(msg.contains("config set api_key --unset"), "{msg}");
                assert!(msg.contains("only once"), "{msg}");
                for var in ["TASKFAST_API_KEY", "TASKFAST_ENV", "TASKFAST_API"] {
                    assert!(msg.contains(var), "{msg}");
                }
                assert!(
                    msg.contains("--config <new-dir>/.taskfast/config.json --env staging init"),
                    "{msg}"
                );
                assert!(!msg.contains("<other-dir>"), "{msg}");
                assert!(
                    msg.contains("only discards the old key") && msg.contains("events.cursor"),
                    "{msg}"
                );
                assert!(!msg.contains("retry"), "{msg}");
                assert!(msg.contains("prod") && msg.contains("staging"), "{msg}");
            }
            other => panic!("expected Usage, got {other:?}"),
        }
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.environment, Some(Environment::Prod));
        assert_eq!(loaded.api_key.as_deref(), Some("am_live_secret0123"));
    }

    #[tokio::test]
    async fn set_environment_refuses_change_from_default_when_unset() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        Config {
            api_key: Some("am_live_secret0123".into()),
            ..Config::default()
        }
        .save(&path)
        .unwrap();

        let err = set_environment(&path, "local").await.unwrap_err();
        assert!(matches!(err, CmdError::Usage(_)), "{err:?}");
        assert_eq!(Config::load(&path).unwrap().environment, None);
    }

    #[tokio::test]
    async fn set_environment_allows_change_without_api_key() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        Config::default().save(&path).unwrap();

        set_environment(&path, "staging").await.unwrap();
        assert_eq!(
            Config::load(&path).unwrap().environment,
            Some(Environment::Staging)
        );
    }

    #[tokio::test]
    async fn set_environment_allows_same_environment_with_api_key() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        Config {
            api_key: Some("am_live_secret0123".into()),
            ..Config::default()
        }
        .save(&path)
        .unwrap();

        set_environment(&path, "production").await.unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.environment, Some(Environment::Prod));
        assert_eq!(loaded.api_key.as_deref(), Some("am_live_secret0123"));
    }

    #[tokio::test]
    async fn set_environment_allows_change_with_empty_api_key() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("config.json");
        Config {
            api_key: Some(String::new()),
            ..Config::default()
        }
        .save(&path)
        .unwrap();

        set_environment(&path, "staging").await.unwrap();
        assert_eq!(
            Config::load(&path).unwrap().environment,
            Some(Environment::Staging)
        );
    }

    #[tokio::test]
    async fn set_environment_unset_refuses_from_staging_while_api_key_saved() {
        let tmp = crate::state_store::private_tempdir();
        let path = tmp.path().join("elsewhere").join("staging.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::set_permissions(
            path.parent().unwrap(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        Config {
            environment: Some(Environment::Staging),
            api_key: Some("am_live_secret0123".into()),
            ..Config::default()
        }
        .save(&path)
        .unwrap();
        let before = std::fs::read(&path).unwrap();

        let err = run(
            &ctx_with(path.clone(), false),
            Command::Set(SetArgs {
                key: "environment".into(),
                value: None,
                unset: true,
            }),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, CmdError::Usage(_)), "{err:?}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}
