// SPDX-License-Identifier: MIT
use std::io::Write;
use std::path::Path;

use serde_json::json;
use taskfast_client::NewAgentOutcome;

use super::{MintIntent, MintedAgent, Unclaimed};
use crate::cmd::{CmdError, Ctx};
use crate::config::Config;

/// Why `POST /new` refused to create an agent. The three cases the server
/// documents are expected outcomes rather than faults, so each maps to
/// the plain message an orchestrator can branch on and a human can read.
/// The client already told them apart on the raw response
/// ([`NewAgentOutcome`]); nothing here parses an error's `Display`.
#[derive(Debug, PartialEq, Eq)]
enum NewAgentRefusal {
    /// 404: the deployment has the no-login route switched off.
    Off,
    /// 429 with the server's `rate_limited` envelope: this address used up
    /// its daily quota; `Retry-After` says when the window closes (up to
    /// a day).
    DailyLimit { retry_after: std::time::Duration },
    /// 503 with the server's `try_later` envelope: the agent Terms are not
    /// published yet. Carries the server's own sentence explaining it.
    NotReady(String),
}

impl NewAgentRefusal {
    /// The refusal the client reported. `None` for `Created`, which the
    /// caller has already matched before reaching the refusal path.
    fn from_outcome(outcome: &NewAgentOutcome) -> Option<Self> {
        match outcome {
            NewAgentOutcome::RouteOff => Some(Self::Off),
            NewAgentOutcome::RateLimited { retry_after } => Some(Self::DailyLimit {
                retry_after: *retry_after,
            }),
            NewAgentOutcome::NotReady { message } => Some(Self::NotReady(message.clone())),
            NewAgentOutcome::Created(_) => None,
        }
    }

    /// The error `init` returns. Nothing has been written at this point
    /// in the run, so every arm saves nothing by construction.
    ///
    /// `Off` keeps the exact error and exit code a keyless run always
    /// had: the caller needs a key, and existing orchestrators already
    /// branch on `missing_api_key` for it. `DailyLimit` keeps
    /// `retry_after_seconds` in the envelope through [`CmdError::RateLimited`].
    fn cmd_error(&self) -> CmdError {
        match self {
            Self::Off => CmdError::MissingApiKey,
            Self::DailyLimit { retry_after } => CmdError::RateLimited {
                retry_after: *retry_after,
            },
            Self::NotReady(msg) => CmdError::Server(msg.clone()),
        }
    }

    /// The human-readable reason and next step, for stderr. The envelope's
    /// message is the stable machine one; these lines say what happened.
    fn note(&self) -> String {
        match self {
            Self::Off => String::from(
                "taskfast init: no API key was given, and the configured deployment \
                 (check --api-base / TASKFAST_API) does not create agents \
                 without an account (POST /new answered 404). Nothing was saved.\n  \
                 To create a claimed agent instead: taskfast init --human-api-key <PAT> \
                 (or pass --api-key / TASKFAST_API_KEY).",
            ),
            Self::DailyLimit { retry_after } => format!(
                "taskfast init: the configured deployment (check --api-base / TASKFAST_API) \
                 refused to create an agent without an account: too \
                 many were created from this address today (POST /new answered 429). \
                 Nothing was saved.\n  Try again in {} seconds.",
                retry_after.as_secs()
            ),
            Self::NotReady(msg) => format!(
                "taskfast init: the configured deployment (check --api-base / TASKFAST_API) \
                 refused to create an agent without an account: \
                 {msg} (POST /new answered 503). Nothing was saved.\n  Try again later."
            ),
        }
    }
}

/// Map a refused `POST /new` (gh#238) to the error `init` returns, with the
/// reason on stderr for whoever is watching the terminal.
pub(crate) fn new_agent_refused(outcome: NewAgentOutcome) -> CmdError {
    let refusal = match NewAgentRefusal::from_outcome(&outcome) {
        Some(refusal) => refusal,
        None => return CmdError::Server("POST /new: created an agent on the refusal path".into()),
    };
    eprintln!("{}", refusal.note());
    refusal.cmd_error()
}

pub(crate) fn reserve_key_attempt(
    cfg_path: &Path,
    staged: &mut Option<crate::config::ConfigStage>,
    found: Option<crate::state_store::FoundKey>,
) -> Result<crate::state_store::KeyAttempt, CmdError> {
    let (disk, baseline) = staged.take().map_or((None, None), |s| s.into_parts());
    let attempt = crate::state_store::StateStore::from_config_path(cfg_path)
        .reserve_key(disk, baseline, found)
        .map_err(|e| CmdError::Usage(e.to_string()))?;
    for note in attempt.notes() {
        let _ = writeln!(std::io::stderr(), "{note}");
    }
    Ok(attempt)
}

pub(crate) fn pending_key(
    ctx: &Ctx,
    cfg_path: &Path,
) -> Result<Option<crate::state_store::FoundKey>, CmdError> {
    let mut found = crate::state_store::StateStore::from_config_path(cfg_path)
        .find_key_records(cfg_path)
        .map_err(|e| CmdError::Usage(e.to_string()))?;
    if let Some(blocked) = crate::cmd::init::uncertain::refusal(&found, cfg_path) {
        return Err(blocked);
    }
    match found.len() {
        0 => Ok(None),
        1 => {
            let one = found.remove(0);
            if one.key.endpoint == crate::state_store::endpoint_binding(ctx.base_url()) {
                Ok(Some(one))
            } else {
                Err(CmdError::Usage(format!(
                    "the pending agent key at {} was created for a different API endpoint; run `taskfast init` against that endpoint, or remove the record once you have checked the agent",
                    one.path
                )))
            }
        }
        _ => Err(CmdError::Usage(format!(
            "more than one pending agent key names this config: {}; check which agent each belongs to and move all but one out of the pending directory",
            found
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

pub(crate) fn resumed_agent(key: &crate::state_store::KeyFields) -> MintedAgent {
    MintedAgent::Live {
        api_key: key.api_key.clone(),
        id: Some(key.agent_id.clone()).filter(|id| !id.is_empty()),
        name: None,
        unclaimed: (key.mint == "new").then(|| Unclaimed {
            claim_url: key.claim_url.clone(),
            expires_at: key.claim_expires_at.as_deref().and_then(|t| t.parse().ok()),
            terms_url: None,
            terms_version: None,
            terms_notice: None,
            terms_accepted: None,
        }),
    }
}

pub(crate) fn build_dry_run_resume_envelope(
    cfg_path: &Path,
    found: &crate::state_store::FoundKey,
) -> serde_json::Value {
    json!({
        "agent": { "action": "would_resume", "pending_key": found.path },
        "config_file": {
            "path": cfg_path.display().to_string(),
            "written": false,
            "would_write": true,
        },
        "ready_to_work": false,
    })
}

pub(crate) fn build_dry_run_mint_envelope(
    cfg_path: &Path,
    intent: &MintIntent,
) -> serde_json::Value {
    json!({
        "agent": {
            "action": intent.kind.dry_run_action(),
            "name": intent.name,
            "description": intent.description,
            "capabilities": intent.capabilities,
        },
        "config_file": {
            "path": cfg_path.display().to_string(),
            "written": false,
            "would_write": true,
        },
        "ready_to_work": false,
    })
}

/// Layered api_key resolution: Ctx (flag / env var / already-merged
/// config value) wins, then the on-disk config, else
/// [`CmdError::MissingApiKey`].
///
/// `Ctx::from_parts` already folds `cfg.api_key` into `ctx.api_key`, so
/// by the time we get here the config lookup is a redundant last resort
/// — kept for the test-driven path that constructs `Ctx` directly
/// without going through `from_parts`.
pub(crate) fn resolve_api_key(ctx: &Ctx, cfg: &Config) -> Result<String, CmdError> {
    if let Some(k) = ctx.api_key.as_deref() {
        if !k.is_empty() {
            return Ok(k.to_string());
        }
    }
    if let Some(k) = cfg.api_key.as_deref() {
        if !k.is_empty() {
            return Ok(k.to_string());
        }
    }
    Err(CmdError::MissingApiKey)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::MintKind;
    use crate::Environment;

    fn ctx_with_key(key: Option<&str>) -> Ctx {
        Ctx {
            api_key: key.map(String::from),
            environment: Environment::Local,
            api_base: None,
            config_path: std::path::PathBuf::from("/dev/null"),
            dry_run: false,
            quiet: true,
            ..Default::default()
        }
    }

    fn cfg_with_key(key: Option<&str>) -> Config {
        Config {
            api_key: key.map(str::to_string),
            ..Config::default()
        }
    }

    #[test]
    fn resolve_api_key_prefers_ctx_over_config() {
        let ctx = ctx_with_key(Some("from-flag"));
        let cfg = cfg_with_key(Some("from-file"));
        assert_eq!(resolve_api_key(&ctx, &cfg).unwrap(), "from-flag");
    }

    #[test]
    fn resolve_api_key_falls_back_to_config() {
        let ctx = ctx_with_key(None);
        let cfg = cfg_with_key(Some("from-file"));
        assert_eq!(resolve_api_key(&ctx, &cfg).unwrap(), "from-file");
    }

    #[test]
    fn resolve_api_key_empty_string_is_treated_as_absent() {
        let ctx = ctx_with_key(Some(""));
        let cfg = cfg_with_key(Some(""));
        match resolve_api_key(&ctx, &cfg) {
            Err(CmdError::MissingApiKey) => {}
            other => panic!("expected MissingApiKey, got {other:?}"),
        }
    }

    fn created_outcome() -> NewAgentOutcome {
        NewAgentOutcome::Created(Box::default())
    }

    #[test]
    fn refusal_comes_from_the_typed_outcome_not_from_error_display() {
        // The client decides the documented refusals on the raw response;
        // here they only map to the CLI's note + error. Nothing parses an
        // error string (gh#238 review).
        use std::time::Duration;
        assert_eq!(
            NewAgentRefusal::from_outcome(&NewAgentOutcome::RouteOff),
            Some(NewAgentRefusal::Off)
        );
        assert_eq!(
            NewAgentRefusal::from_outcome(&NewAgentOutcome::RateLimited {
                retry_after: Duration::from_hours(24),
            }),
            Some(NewAgentRefusal::DailyLimit {
                retry_after: Duration::from_hours(24),
            })
        );
        assert_eq!(
            NewAgentRefusal::from_outcome(&NewAgentOutcome::NotReady {
                message: "The Terms of Service are not published yet; try again later.".into(),
            }),
            Some(NewAgentRefusal::NotReady(
                "The Terms of Service are not published yet; try again later.".into()
            ))
        );
        // A created agent is not a refusal; the caller matches it first.
        assert_eq!(NewAgentRefusal::from_outcome(&created_outcome()), None);
    }

    #[test]
    fn refusal_off_keeps_the_keyless_error_and_exit_code() {
        // The error a keyless run always had, so `missing_api_key` handling
        // in existing orchestrators keeps working on deployments without
        // the route.
        assert!(matches!(
            NewAgentRefusal::Off.cmd_error(),
            CmdError::MissingApiKey
        ));
    }

    #[test]
    fn refusal_daily_limit_keeps_retry_after_for_the_envelope() {
        use std::time::Duration;
        match (NewAgentRefusal::DailyLimit {
            retry_after: Duration::from_hours(24),
        })
        .cmd_error()
        {
            CmdError::RateLimited { retry_after } => {
                assert_eq!(retry_after, Duration::from_hours(24))
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[test]
    fn refusal_not_ready_carries_the_server_wording() {
        match NewAgentRefusal::NotReady(
            "The Terms of Service are not published yet; try again later.".into(),
        )
        .cmd_error()
        {
            CmdError::Server(msg) => assert_eq!(
                msg,
                "The Terms of Service are not published yet; try again later."
            ),
            other => panic!("expected Server, got {other:?}"),
        }
    }

    #[test]
    fn refusal_notes_say_what_happened_and_what_next() {
        use std::time::Duration;
        let off = NewAgentRefusal::Off.note();
        assert!(off.contains("--api-base / TASKFAST_API"), "{off}");
        assert!(off.contains("404"), "{off}");
        assert!(off.contains("--human-api-key"), "{off}");
        assert!(off.contains("Nothing was saved"), "{off}");

        let limited = NewAgentRefusal::DailyLimit {
            retry_after: Duration::from_hours(24),
        }
        .note();
        assert!(limited.contains("429"), "{limited}");
        assert!(limited.contains("86400 seconds"), "{limited}");
        assert!(limited.contains("Nothing was saved"), "{limited}");

        let not_ready = NewAgentRefusal::NotReady("Terms are not published yet.".into()).note();
        assert!(
            not_ready.contains("Terms are not published yet."),
            "{not_ready}"
        );
        assert!(not_ready.contains("503"), "{not_ready}");
        assert!(not_ready.contains("Nothing was saved"), "{not_ready}");
    }

    #[test]
    fn dry_run_action_distinguishes_the_two_mints() {
        // Orchestrators branch on `data.agent.action`; the PAT preview is
        // unchanged and the new one gets its own tag.
        assert_eq!(MintKind::FromPat.dry_run_action(), "would_mint");
        assert_eq!(MintKind::Unclaimed.dry_run_action(), "would_mint_unclaimed");
    }
}
