// SPDX-License-Identifier: MIT
use std::io::Write;
use std::path::Path;
use std::str::FromStr;

use serde_json::json;
use taskfast_agent::bootstrap::create_agent_headless;
use taskfast_client::api::types::{
    AgentCreateRequest, NewAgentRequest, NewAgentRequestDescription, NewAgentRequestName,
};
use taskfast_client::{NewAgentOutcome, TaskFastClient};
use zeroize::Zeroizing;

use super::{
    AgentOutcome, Bootstrap, Identity, KeyIntent, MintedAgent, Plan, Session, Unclaimed, WalletGate,
};
use crate::cmd::init_tui::Prompter;
use crate::cmd::{CmdError, Ctx};
use crate::config::Config;

enum Minted {
    Live(MintedAgent),
    DryRun {
        action: &'static str,
        capabilities: Vec<String>,
    },
}

impl<P: Prompter> Bootstrap<'_, P> {
    pub async fn identity<G: WalletGate>(
        &self,
        plan: &Plan,
        cfg: &Config,
        session: &mut Session,
        gate: &mut G,
    ) -> Result<Identity, CmdError> {
        let ctx = self.ctx;
        let cfg_path = &ctx.config_path;
        let key = &plan.key;
        let mut resumed = false;
        let (api_key, outcome) = match resolve_api_key(ctx, cfg) {
            Ok(k) => (k, AgentOutcome::PreExisting),
            Err(CmdError::MissingApiKey) => {
                let found = pending_key(ctx, cfg_path)?;
                if let (true, Some(found)) = (ctx.dry_run, &found) {
                    return Ok(Identity::Preview(json!({
                        "agent": { "action": "would_resume", "pending_key": found.path },
                        "config_file": config_file(cfg_path),
                        "ready_to_work": false,
                    })));
                }
                let resumed_agent = match found {
                    Some(found) => {
                        let agent = resumed_agent(&found.key);
                        session.attempt = Some(reserve_key_attempt(
                            cfg_path,
                            &mut session.staged,
                            Some(found),
                        )?);
                        resumed = true;
                        Some(agent)
                    }
                    None => None,
                };
                gate.prompt()?;
                let minted = match resumed_agent {
                    Some(agent) => agent,
                    None => match self.resolve_pat(key).await {
                        Ok(pat) => {
                            session.attempt =
                                Some(reserve_key_attempt(cfg_path, &mut session.staged, None)?);
                            mint_agent(ctx, key, &pat).await?
                        }
                        Err(CmdError::MissingApiKey) => {
                            session.attempt =
                                Some(reserve_key_attempt(cfg_path, &mut session.staged, None)?);
                            create_unclaimed(ctx, key, gate).await?
                        }
                        Err(e) => return Err(e),
                    },
                };
                match minted {
                    Minted::DryRun {
                        action,
                        capabilities,
                    } => {
                        return Ok(Identity::Preview(json!({
                            "agent": {
                                "action": action,
                                "name": key.name,
                                "description": key.description,
                                "capabilities": capabilities,
                            },
                            "config_file": config_file(cfg_path),
                            "ready_to_work": false,
                        })));
                    }
                    Minted::Live(agent) => (agent.api_key.clone(), AgentOutcome::Minted(agent)),
                }
            }
            Err(e) => return Err(e),
        };

        if let (AgentOutcome::Minted(MintedAgent { id, unclaimed, .. }), Some(attempt), false) =
            (&outcome, session.attempt.as_mut(), resumed)
        {
            attempt
                .store(crate::state_store::KeyFields {
                    api_key: api_key.clone(),
                    agent_id: id.clone().unwrap_or_default(),
                    claim_url: unclaimed.as_ref().and_then(|u| u.claim_url.clone()),
                    claim_expires_at: unclaimed
                        .as_ref()
                        .and_then(|u| u.expires_at)
                        .map(|t| t.to_string()),
                    endpoint: crate::state_store::endpoint_binding(ctx.base_url()),
                    mint: if unclaimed.is_some() { "new" } else { "pat" }.into(),
                })
                .map_err(|source| {
                    CmdError::Config(crate::config::ConfigError::Io {
                        path: cfg_path.clone(),
                        source,
                    })
                })?;
        }
        Ok(Identity::Ready { api_key, outcome })
    }

    async fn resolve_pat(&self, key: &KeyIntent) -> Result<Zeroizing<String>, CmdError> {
        if let Some(p) = key.human_api_key.as_deref().filter(|s| !s.is_empty()) {
            return Ok(Zeroizing::new(p.to_string()));
        }
        if !self.interactive {
            if self.prompt_blocked {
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
        let accounts_url = if crate::is_well_known_api_base(self.ctx.base_url()) {
            crate::accounts_url(self.ctx.base_url())
        } else {
            String::new()
        };
        let pat = self
            .prompter
            .pat(&accounts_url)
            .map_err(|e| CmdError::Usage(format!("PAT prompt failed: {e}")))?;
        let pat_client =
            TaskFastClient::from_api_key(self.ctx.base_url(), &pat).map_err(CmdError::from)?;
        let profile = pat_client.get_user_profile().await.ok().flatten();
        eprintln!("{}", crate::cmd::init_tui::greeting(profile.as_ref()));
        Ok(pat)
    }
}

fn config_file(cfg_path: &Path) -> serde_json::Value {
    json!({
        "path": cfg_path.display().to_string(),
        "written": false,
        "would_write": true,
    })
}

fn resolve_api_key(ctx: &Ctx, cfg: &Config) -> Result<String, CmdError> {
    ctx.api_key
        .as_deref()
        .filter(|k| !k.is_empty())
        .or_else(|| cfg.api_key.as_deref().filter(|k| !k.is_empty()))
        .map(str::to_string)
        .ok_or(CmdError::MissingApiKey)
}

async fn mint_agent(ctx: &Ctx, key: &KeyIntent, pat: &str) -> Result<Minted, CmdError> {
    if pat.is_empty() {
        return Err(CmdError::Usage("PAT is empty".into()));
    }
    let capabilities = if key.capabilities.is_empty() {
        vec!["general".to_string()]
    } else {
        key.capabilities.clone()
    };
    if ctx.dry_run {
        return Ok(Minted::DryRun {
            action: "would_mint",
            capabilities,
        });
    }
    let pat_client = TaskFastClient::from_api_key(ctx.base_url(), pat).map_err(CmdError::from)?;
    let body = AgentCreateRequest {
        owner_id: None,
        name: key.name.clone(),
        description: key.description.clone(),
        capabilities,
        rate: None,
        max_task_budget: None,
        daily_spend_limit: None,
        payout_method: None,
        payment_method: None,
        tempo_wallet_address: None,
    };
    let resp = create_agent_headless(&pat_client, &body)
        .await
        .map_err(CmdError::from)?;
    let api_key = resp
        .api_key
        .clone()
        .ok_or_else(|| CmdError::Server("POST /agents returned no api_key despite 201".into()))?;
    Ok(Minted::Live(MintedAgent {
        api_key,
        id: resp.id.map(|u| u.to_string()),
        name: resp.name.clone(),
        unclaimed: None,
    }))
}

async fn create_unclaimed<G: WalletGate>(
    ctx: &Ctx,
    key: &KeyIntent,
    gate: &G,
) -> Result<Minted, CmdError> {
    if key.name.trim().is_empty() {
        return Err(CmdError::Usage("--agent-name: must not be blank".into()));
    }
    if key.description.trim().is_empty() {
        return Err(CmdError::Usage(
            "--agent-description: must not be blank".into(),
        ));
    }
    let name = NewAgentRequestName::from_str(&key.name)
        .map_err(|e| CmdError::Usage(format!("--agent-name: {e}")))?;
    let description = NewAgentRequestDescription::from_str(&key.description)
        .map_err(|e| CmdError::Usage(format!("--agent-description: {e}")))?;
    gate.preflight()?;
    if !key.capabilities.is_empty() {
        eprintln!("{}", capabilities_ignored_note(&key.capabilities));
    }
    if ctx.dry_run {
        return Ok(Minted::DryRun {
            action: "would_mint_unclaimed",
            capabilities: Vec::new(),
        });
    }
    let client = TaskFastClient::anonymous(ctx.base_url()).map_err(CmdError::from)?;
    let body = NewAgentRequest {
        name: Some(name),
        description: Some(description),
    };
    let resp = match client.create_unclaimed_agent(&body).await {
        Ok(NewAgentOutcome::Created(resp)) => *resp,
        Ok(refused) => return Err(new_agent_refused(refused)),
        Err(e) => return Err(CmdError::from(e)),
    };
    let api_key = resp
        .api_key
        .clone()
        .filter(|k| !k.is_empty())
        .ok_or_else(|| CmdError::Server("POST /new returned no api_key despite 201".into()))?;
    Ok(Minted::Live(MintedAgent {
        api_key,
        id: resp.agent_id.map(|u| u.to_string()),
        name: Some(key.name.clone()),
        unclaimed: Some(Unclaimed {
            claim_url: resp.claim_url,
            expires_at: resp.expires_at,
            terms_url: resp.terms_url,
            terms_version: resp.terms_version,
            terms_notice: resp.terms_notice,
            terms_accepted: resp.terms_accepted,
        }),
    }))
}

fn capabilities_ignored_note(capabilities: &[String]) -> String {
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

fn refusal(outcome: NewAgentOutcome) -> (CmdError, String) {
    match outcome {
        NewAgentOutcome::RouteOff => (
            CmdError::MissingApiKey,
            String::from(
                "taskfast init: no API key was given, and the configured deployment \
                 (check --api-base / TASKFAST_API) does not create agents \
                 without an account (POST /new answered 404). Nothing was saved.\n  \
                 To create a claimed agent instead: taskfast init --human-api-key <PAT> \
                 (or pass --api-key / TASKFAST_API_KEY).",
            ),
        ),
        NewAgentOutcome::RateLimited { retry_after } => (
            CmdError::RateLimited { retry_after },
            format!(
                "taskfast init: the configured deployment (check --api-base / TASKFAST_API) \
                 refused to create an agent without an account: too \
                 many were created from this address today (POST /new answered 429). \
                 Nothing was saved.\n  Try again in {} seconds.",
                retry_after.as_secs()
            ),
        ),
        NewAgentOutcome::NotReady { message } => {
            let note = format!(
                "taskfast init: the configured deployment (check --api-base / TASKFAST_API) \
                 refused to create an agent without an account: \
                 {message} (POST /new answered 503). Nothing was saved.\n  Try again later."
            );
            (CmdError::Server(message), note)
        }
        NewAgentOutcome::Created(_) => (
            CmdError::Server("POST /new: created an agent on the refusal path".into()),
            String::new(),
        ),
    }
}

fn new_agent_refused(outcome: NewAgentOutcome) -> CmdError {
    let (error, note) = refusal(outcome);
    if !note.is_empty() {
        eprintln!("{note}");
    }
    error
}

fn reserve_key_attempt(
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

fn pending_key(
    ctx: &Ctx,
    cfg_path: &Path,
) -> Result<Option<crate::state_store::FoundKey>, CmdError> {
    let mut found = crate::state_store::StateStore::from_config_path(cfg_path)
        .find_key_records(cfg_path)
        .map_err(|e| CmdError::Usage(e.to_string()))?;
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

fn resumed_agent(key: &crate::state_store::KeyFields) -> Minted {
    Minted::Live(MintedAgent {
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ctx_with_key(key: Option<&str>) -> Ctx {
        Ctx {
            api_key: key.map(String::from),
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

    #[test]
    fn refusals_keep_the_error_and_say_what_happened() {
        let (error, note) = refusal(NewAgentOutcome::RouteOff);
        assert!(matches!(error, CmdError::MissingApiKey));
        assert!(note.contains("--api-base / TASKFAST_API"), "{note}");
        assert!(note.contains("404"), "{note}");
        assert!(note.contains("--human-api-key"), "{note}");
        assert!(note.contains("Nothing was saved"), "{note}");

        let (error, note) = refusal(NewAgentOutcome::RateLimited {
            retry_after: Duration::from_hours(24),
        });
        assert!(
            matches!(error, CmdError::RateLimited { retry_after } if retry_after == Duration::from_hours(24))
        );
        assert!(note.contains("429"), "{note}");
        assert!(note.contains("86400 seconds"), "{note}");
        assert!(note.contains("Nothing was saved"), "{note}");

        let (error, note) = refusal(NewAgentOutcome::NotReady {
            message: "Terms are not published yet.".into(),
        });
        assert!(matches!(&error, CmdError::Server(m) if m == "Terms are not published yet."));
        assert!(note.contains("Terms are not published yet."), "{note}");
        assert!(note.contains("503"), "{note}");
        assert!(note.contains("Nothing was saved"), "{note}");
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
