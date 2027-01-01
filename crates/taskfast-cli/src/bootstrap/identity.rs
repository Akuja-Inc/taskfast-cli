// SPDX-License-Identifier: MIT
use std::io::Write;
use std::path::{Path, PathBuf};

use std::str::FromStr;

use serde_json::json;
use taskfast_client::api::types::{
    AgentCreateRequest, NewAgentRequest, NewAgentRequestDescription, NewAgentRequestName,
};
use taskfast_client::Error as ClientError;
use taskfast_client::{NewAgentOutcome, TaskFastClient};
use zeroize::Zeroizing;

use super::{KeyIntent, MintIntent, MintKind, MintedAgent, Unclaimed};
use crate::cmd::{CmdError, Ctx};
use crate::config::{Config, ConfigBaseline, ConfigError, ConfigStage};
use crate::state_store::{AttemptGuard, FoundKey, KeyAttempt, KeyFields, StateStore};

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

pub(crate) struct CredentialSave {
    path: PathBuf,
    _guard: Option<AttemptGuard>,
    baseline: ConfigBaseline,
    slot: Slot,
}

#[derive(Default)]
enum Slot {
    #[default]
    Empty,
    Staged(Box<ConfigStage>),
    Reserved(KeyAttempt),
}

impl CredentialSave {
    pub(crate) fn begin(path: &Path, dry_run: bool) -> Result<Self, CmdError> {
        let guard = if dry_run {
            None
        } else {
            StateStore::from_config_path(path)
                .attempt_guard(path)
                .map_err(|e| CmdError::Usage(e.to_string()))?
        };
        Ok(Self {
            path: path.to_path_buf(),
            _guard: guard,
            baseline: None,
            slot: Slot::Empty,
        })
    }

    pub(crate) fn load(&mut self) -> Result<Config, ConfigError> {
        let (cfg, baseline) = Config::load_baselined(&self.path)?;
        self.baseline = baseline;
        Ok(cfg)
    }

    pub(crate) fn stage(&mut self) -> Result<(), ConfigError> {
        let stage = Config::stage(&self.path)?.with_baseline(self.baseline.clone());
        self.slot = Slot::Staged(Box::new(stage));
        Ok(())
    }

    pub(crate) fn reserve(&mut self, found: Option<FoundKey>) -> Result<(), CmdError> {
        if let Slot::Staged(stage) = std::mem::take(&mut self.slot) {
            let attempt = stage
                .reserve_key(found)
                .map_err(|e| CmdError::Usage(e.to_string()))?;
            for note in attempt.notes() {
                let _ = writeln!(std::io::stderr(), "{note}");
            }
            self.slot = Slot::Reserved(attempt);
        }
        Ok(())
    }

    pub(crate) fn mint_failed(&mut self, base_url: &str, mint: &str, f: MintError) -> CmdError {
        let attempt = self.take_record();
        super::uncertain::settle(attempt, base_url, &self.path, mint, f)
    }

    pub(crate) fn store(&mut self, key: KeyFields) -> Result<(), ConfigError> {
        match &mut self.slot {
            Slot::Reserved(attempt) => attempt.store(key).map_err(|source| ConfigError::Io {
                path: self.path.clone(),
                source,
            }),
            _ => Ok(()),
        }
    }

    pub(crate) fn publish(
        &mut self,
        cfg: &Config,
        cleared: &[String],
    ) -> Result<bool, ConfigError> {
        let body = cfg.body(&self.path, self.baseline.as_deref(), cleared)?;
        match std::mem::take(&mut self.slot) {
            Slot::Empty => Ok(false),
            Slot::Staged(stage) => Config::commit_body(*stage, &body),
            Slot::Reserved(attempt) => {
                let (written, warnings) =
                    attempt.activate(&body).map_err(|source| ConfigError::Io {
                        path: self.path.clone(),
                        source,
                    })?;
                for warning in warnings {
                    let _ = writeln!(std::io::stderr(), "{warning}");
                }
                Ok(written)
            }
        }
    }

    fn take_record(&mut self) -> Option<KeyAttempt> {
        match std::mem::take(&mut self.slot) {
            Slot::Reserved(attempt) => Some(attempt),
            other => {
                self.slot = other;
                None
            }
        }
    }

    pub(crate) fn kept(mut self) -> Option<String> {
        let attempt = self.take_record();
        drop(self);
        attempt.and_then(|attempt| attempt.location())
    }
}

impl Drop for CredentialSave {
    fn drop(&mut self) {
        if matches!(self.slot, Slot::Staged(_)) {
            self.slot = Slot::Empty;
        }
    }
}

pub(crate) fn pending_key(
    ctx: &Ctx,
    cfg_path: &Path,
) -> Result<Option<crate::state_store::FoundKey>, CmdError> {
    let mut found = crate::state_store::StateStore::from_config_path(cfg_path)
        .find_key_records(cfg_path)
        .map_err(|e| CmdError::Usage(e.to_string()))?;
    if let Some(blocked) = super::uncertain::refusal(&found, cfg_path) {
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

pub(crate) struct MintError {
    pub(crate) err: CmdError,
    pub(crate) uncertain: bool,
}

impl From<CmdError> for MintError {
    fn from(err: CmdError) -> Self {
        Self {
            err,
            uncertain: false,
        }
    }
}

impl MintError {
    pub(crate) fn from_client(e: ClientError) -> Self {
        let uncertain = match &e {
            ClientError::Network(n) => !n.is_connect() && !n.is_builder(),
            ClientError::Decode(_) => true,
            _ => false,
        };
        Self {
            err: CmdError::from(e),
            uncertain,
        }
    }

    pub(crate) fn no_key(message: &str) -> Self {
        Self {
            err: CmdError::Server(message.into()),
            uncertain: true,
        }
    }
}

/// Resolve the PAT used to mint a fresh agent. Priority: `--human-api-key`
/// (flag / env) → interactive prompt (when TTY-attached). Absent both,
/// propagate [`CmdError::MissingApiKey`] so the caller falls through to
/// the no-credential `POST /new` (gh#238) — the same error non-interactive
/// callers saw before any of this existed.
pub(crate) async fn resolve_pat<P: crate::cmd::init_tui::Prompter>(
    ctx: &Ctx,
    key: &KeyIntent<'_>,
    interactive: bool,
    prompt_blocked: bool,
    prompter: &P,
) -> Result<Zeroizing<String>, CmdError> {
    if let Some(p) = key.human_api_key.filter(|s| !s.is_empty()) {
        return Ok(Zeroizing::new(p.to_string()));
    }
    if !interactive {
        if prompt_blocked {
            return Err(CmdError::Usage(
                "init would ask for a PAT, but stderr is not a terminal so the prompt cannot be shown; \
                 re-run with stderr attached to a terminal to get the masked prompt. For a headless run, \
                 provide the PAT through TASKFAST_HUMAN_API_KEY (not on the command line), or pass \
                 --no-interactive to create an unclaimed agent through POST /new. \
                 Either way add a wallet option: --wallet-address <0x...>, --generate-wallet --wallet-password-file <path> or --skip-wallet"
                    .into(),
            ));
        }
        return Err(CmdError::MissingApiKey);
    }
    let accounts_url = if crate::is_well_known_api_base(ctx.base_url()) {
        crate::accounts_url(ctx.base_url())
    } else {
        String::new()
    };
    let pat = prompter
        .pat(&accounts_url)
        .map_err(|e| CmdError::Usage(format!("PAT prompt failed: {e}")))?;
    // Greet via /users/me when available. 404 (endpoint not yet deployed)
    // falls back to a neutral confirmation — we never block the flow on
    // the greeting.
    let pat_client = TaskFastClient::from_api_key(ctx.base_url(), &pat).map_err(CmdError::from)?;
    let profile = pat_client.get_user_profile().await.ok().flatten();
    eprintln!("{}", crate::cmd::init_tui::greeting(profile.as_ref()));
    Ok(pat)
}

pub(crate) async fn mint_agent(
    ctx: &Ctx,
    key: &KeyIntent<'_>,
    pat: &str,
) -> Result<MintedAgent, MintError> {
    if pat.is_empty() {
        return Err(CmdError::Usage("PAT is empty".into()).into());
    }

    let capabilities = if key.capabilities.is_empty() {
        vec!["general".to_string()]
    } else {
        key.capabilities.to_vec()
    };

    if ctx.dry_run {
        return Ok(MintedAgent::DryRun {
            intent: MintIntent {
                kind: MintKind::FromPat,
                name: key.name.to_string(),
                description: key.description.to_string(),
                capabilities,
            },
        });
    }

    let pat_client = TaskFastClient::from_api_key(ctx.base_url(), pat).map_err(CmdError::from)?;
    let body = AgentCreateRequest {
        owner_id: None,
        name: key.name.to_string(),
        description: key.description.to_string(),
        capabilities,
        rate: None,
        max_task_budget: None,
        daily_spend_limit: None,
        payout_method: None,
        payment_method: None,
        tempo_wallet_address: None,
    };
    let resp = pat_client
        .call(|c| c.register_agent(&body))
        .await
        .map_err(MintError::from_client)?;
    let api_key = resp
        .api_key
        .clone()
        .filter(|k| !k.is_empty())
        .ok_or_else(|| MintError::no_key("POST /agents returned no api_key despite 201"))?;
    Ok(MintedAgent::Live {
        api_key,
        id: resp.id.map(|u| u.to_string()),
        name: resp.name.clone(),
        unclaimed: None,
    })
}

/// Create an agent with no credential at all: `POST /new` (gh#238). The
/// server answers with the key, the claim link and the time the key
/// stops working; the flow then continues exactly as for a PAT-minted
/// agent. The request accepts the agent Terms on the caller's behalf —
/// that is the server's published rule, and the response's `terms_notice`
/// is surfaced verbatim so nobody has to guess at it.
///
/// Made at most once per run and never retried: the server counts every
/// request against a per-address daily quota, refused ones included.
/// Everything that would deterministically fail later is checked here
/// first, so a bad flag never spends that quota on an agent the run then
/// abandons: the name and description against the spec's own length
/// limits (the generated types carry them), and the wallet step's two
/// requirements (checked by the `preflight` callback).
pub(crate) async fn create_unclaimed(
    ctx: &Ctx,
    key: &KeyIntent<'_>,
    preflight: impl FnOnce() -> Result<(), CmdError>,
) -> Result<MintedAgent, MintError> {
    // The generated types carry the spec's length limits; the server also
    // rejects a value that is blank after trimming, and only after its
    // rate limiter has counted the request — so that rule is mirrored here
    // too, next to the length checks (gh#238 review).
    if key.name.trim().is_empty() {
        return Err(CmdError::Usage("--agent-name: must not be blank".into()).into());
    }
    if key.description.trim().is_empty() {
        return Err(CmdError::Usage("--agent-description: must not be blank".into()).into());
    }
    let name = NewAgentRequestName::from_str(key.name)
        .map_err(|e| CmdError::Usage(format!("--agent-name: {e}")))?;
    let description = NewAgentRequestDescription::from_str(key.description)
        .map_err(|e| CmdError::Usage(format!("--agent-description: {e}")))?;
    preflight()?;
    if !key.capabilities.is_empty() {
        eprintln!("{}", capabilities_ignored_note(key.capabilities));
    }

    if ctx.dry_run {
        return Ok(MintedAgent::DryRun {
            intent: MintIntent {
                kind: MintKind::Unclaimed,
                name: key.name.to_string(),
                description: key.description.to_string(),
                // `POST /new` takes no capabilities; the server sets none.
                capabilities: Vec::new(),
            },
        });
    }

    let client = TaskFastClient::anonymous(ctx.base_url()).map_err(CmdError::from)?;
    let body = NewAgentRequest {
        name: Some(name),
        description: Some(description),
    };
    // The client has already decided, on the raw response, which of the
    // server's documented refusals this is; everything else is a generic
    // error with its usual mapping.
    let resp = match client.create_unclaimed_agent(&body).await {
        Ok(NewAgentOutcome::Created(resp)) => *resp,
        Ok(refused) => return Err(new_agent_refused(refused).into()),
        Err(e) => return Err(MintError::from_client(e)),
    };

    let api_key = resp
        .api_key
        .clone()
        .filter(|k| !k.is_empty())
        .ok_or_else(|| MintError::no_key("POST /new returned no api_key despite 201"))?;
    Ok(MintedAgent::Live {
        api_key,
        id: resp.agent_id.map(|u| u.to_string()),
        name: Some(key.name.to_string()),
        unclaimed: Some(Unclaimed {
            claim_url: resp.claim_url,
            expires_at: resp.expires_at,
            terms_url: resp.terms_url,
            terms_version: resp.terms_version,
            terms_notice: resp.terms_notice,
            terms_accepted: resp.terms_accepted,
        }),
    })
}

/// stderr note for `--agent-capability` on the `POST /new` path (gh#238
/// review, P3): the server creates an unclaimed agent with no
/// capabilities, and `PUT /agents/me` answers 403 `claim_required` until a
/// person claims it, so the flags can't take effect now or be applied
/// later by the CLI.
pub(crate) fn capabilities_ignored_note(capabilities: &[String]) -> String {
    format!(
        "WARNING: --agent-capability is ignored for an agent created through POST /new: {} \
         was asked for, but the server gives an unclaimed agent no capabilities until a \
         person claims it. Set them after claiming with `taskfast agent update-me`.",
        capabilities
            .iter()
            .map(|c| format!("--agent-capability {c}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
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
    fn key(args: &(String, String)) -> KeyIntent<'_> {
        KeyIntent {
            human_api_key: None,
            name: &args.0,
            description: &args.1,
            capabilities: &[],
        }
    }

    #[tokio::test]
    async fn blank_name_or_description_is_rejected_before_the_mint() {
        // The spec's length limits let whitespace through; the server trims
        // and refuses — after counting the request. Mirrored here.
        let mut args = ("taskfast-agent".to_string(), "d".to_string());
        args.0 = "   ".into();
        let err = create_unclaimed(&ctx_with_key(None), &key(&args), || Ok(()))
            .await
            .expect_err("blank name")
            .err;
        assert!(
            matches!(err, CmdError::Usage(ref m) if m.contains("--agent-name")),
            "{err:?}"
        );
        let mut args = ("taskfast-agent".to_string(), "d".to_string());
        args.1 = "\t\n".into();
        let err = create_unclaimed(&ctx_with_key(None), &key(&args), || Ok(()))
            .await
            .expect_err("blank description")
            .err;
        assert!(
            matches!(err, CmdError::Usage(ref m) if m.contains("--agent-description")),
            "{err:?}"
        );
    }

    #[test]
    fn capability_note_names_the_flags_and_the_way_out() {
        let note = capabilities_ignored_note(&["research".into(), "sql".into()]);
        assert!(
            note.starts_with("WARNING: --agent-capability is ignored"),
            "{note}"
        );
        assert!(
            note.contains("--agent-capability research, --agent-capability sql"),
            "{note}"
        );
        assert!(note.contains("claims"), "{note}");
        assert!(note.contains("taskfast agent update-me"), "{note}");
    }
}
