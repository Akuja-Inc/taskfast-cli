// SPDX-License-Identifier: MIT
//! The `taskfast init` run: `run_inner` and the steps it drives, moved
//! verbatim out of `cmd/init.rs` (#272 S5d-1).

use std::io::Write;
use std::path::Path;

use super::uncertain;
use crate::bootstrap::{
    apply_wallet_mode_prompt, check_generated_keystore, maybe_configure_webhook,
    maybe_request_faucet, preflight_wallet_args, provision_wallet, refuse_alias,
    refuse_saved_keystore, shell_quote, warn_if_unfunded, FaucetOutcome, PromptedWallet,
    WalletOutcome, WebhookOutcome,
};
use crate::bootstrap::{
    build_dry_run_mint_envelope, build_dry_run_resume_envelope, create_unclaimed, mint_agent,
    pending_key, reserve_key_attempt, resolve_api_key, resolve_pat, resumed_agent, AgentOutcome,
    KeyIntent, MintedAgent,
};
use crate::cmd::init::Args;
use crate::cmd::{CmdError, CmdResult, Ctx};
use crate::config::Config;
use crate::envelope::Envelope;

use serde_json::json;
use taskfast_client::api::types::AgentReadiness;

/// Wallet status string emitted by the server when the agent hasn't
/// registered one yet. `AgentReadinessChecks.wallet.status == "complete"`
/// means it's already done.
/// Wallet status string emitted by the server when the agent hasn't
/// registered one yet. `AgentReadinessChecks.wallet.status == "complete"`
/// means it's already done.
const WALLET_STATUS_COMPLETE: &str = "complete";

#[derive(Default)]
struct Resume {
    attempt: Option<crate::state_store::KeyAttempt>,
    saved: bool,
}

pub(super) fn unset_hint(config: &Path) -> String {
    let absolute = std::path::absolute(config).unwrap_or_else(|_| config.to_path_buf());
    match shell_quote(&absolute) {
        Some(quoted) => format!("`taskfast --config {quoted} config set api_key --unset`"),
        None => "`taskfast --config <that argument> config set api_key --unset`, reusing the exact `--config` argument from this run".to_string(),
    }
}

pub(crate) async fn run_inner<P: crate::cmd::init_tui::Prompter>(
    ctx: &Ctx,
    args: Args,
    prompter: &P,
    faucet_url: &str,
    interactive: bool,
    prompt_blocked: bool,
) -> CmdResult {
    let mut resume = Resume::default();
    let result = run_steps(
        ctx,
        args,
        prompter,
        faucet_url,
        interactive,
        prompt_blocked,
        &mut resume,
    )
    .await;
    let kept = resume
        .attempt
        .as_ref()
        .filter(|_| !resume.saved)
        .and_then(|attempt| attempt.location());
    match (result, kept) {
        (Err(e), Some(location)) => {
            let next = if matches!(e, CmdError::Auth(_)) {
                format!(
                    "once you have checked the agent, retire it with {}",
                    unset_hint(&ctx.config_path)
                )
            } else {
                "a rerun resumes it".to_string()
            };
            Err(e.with_note(&format!(
                "the pending key record {location} is kept; {next}"
            )))
        }
        (result, _) => result,
    }
}

async fn run_steps<P: crate::cmd::init_tui::Prompter>(
    ctx: &Ctx,
    mut args: Args,
    prompter: &P,
    faucet_url: &str,
    interactive: bool,
    prompt_blocked: bool,
    resume: &mut Resume,
) -> CmdResult {
    let cfg_path = ctx.config_path.clone();
    // 1. Load any existing config so re-running init is idempotent. A
    //    config-supplied api_key is layered under the CLI/env sources
    //    Ctx already resolved (flag > env var > config).
    let _attempt = if ctx.dry_run {
        None
    } else {
        crate::state_store::StateStore::from_config_path(&cfg_path)
            .attempt_guard(&cfg_path)
            .map_err(|e| CmdError::Usage(e.to_string()))?
    };
    if !ctx.dry_run {
        check_generated_keystore(&args, &cfg_path)?;
    }
    let (mut cfg, baseline) = Config::load_baselined(&cfg_path)?;
    let save_refusal = match cfg.ensure_writable(&cfg_path) {
        Err(e) if ctx.dry_run => Some(e.to_string()),
        Err(e) => return Err(e.into()),
        Ok(()) => None,
    };
    let url_set = args
        .webhook_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    if let (true, Some(secret)) = (url_set, &args.webhook_secret_file) {
        let flag = args
            .keystore_path
            .as_deref()
            .filter(|_| args.generate_wallet && !args.skip_wallet);
        if let Some(key) = flag {
            refuse_alias(("--webhook-secret-file", secret), ("--keystore-path", key))?;
        }
        refuse_saved_keystore(
            ("--webhook-secret-file", secret),
            cfg.keystore_path.as_deref(),
        )?;
        refuse_alias(("--webhook-secret-file", secret), ("--config", &cfg_path))?;
    }
    // The key as it was on disk when the run started, for step 4's check
    // that a claim link saved earlier still belongs to the key in use.
    let config_api_key_on_start = cfg.api_key.clone();
    let mut staged = if ctx.dry_run {
        None
    } else {
        Some(Config::stage(&cfg_path)?.with_baseline(baseline.clone()))
    };

    // 1a. Resolve the agent API key. If none is available, mint one:
    //     from a user PAT when the caller supplied one (or, on a TTY, typed
    //     one in), else through the no-credential `POST /new`. Under
    //     --dry-run both short-circuit before any POST and return early —
    //     the rest of the flow depends on a real key.
    //
    //     A PAT goes first on purpose: its agent is claimed from the start,
    //     while a `POST /new` agent needs a person to open the claim link
    //     within 72 hours. The interactive prompt is TTY-only, so a script
    //     with no key at all goes straight to `POST /new`.
    let mut prompted: Option<PromptedWallet> = None;
    let mut resumed = false;
    let (api_key, agent_outcome) = match resolve_api_key(ctx, &cfg) {
        Ok(k) => (k, AgentOutcome::PreExisting),
        Err(CmdError::MissingApiKey) => {
            let found = pending_key(ctx, &cfg_path)?;
            if let (true, Some(found)) = (ctx.dry_run, &found) {
                let mut data = build_dry_run_resume_envelope(&cfg_path, found);
                block_agent(&mut data, save_refusal.as_deref());
                return Ok(dry_run_envelope(ctx, data, save_refusal.as_deref()));
            }
            let resumed_agent = match found {
                Some(found) => {
                    let agent = resumed_agent(&found.key);
                    resume.attempt =
                        Some(reserve_key_attempt(&cfg_path, &mut staged, Some(found))?);
                    resumed = true;
                    Some(agent)
                }
                None => None,
            };
            if interactive
                && !ctx.dry_run
                && args.keystore_path.is_some()
                && args.wallet_address.is_none()
                && !args.generate_wallet
                && !args.skip_wallet
            {
                prompted = apply_wallet_mode_prompt(&mut args, prompter)?;
                check_generated_keystore(&args, &cfg_path)?;
            }
            let key = KeyIntent {
                human_api_key: args.human_api_key.as_deref(),
                name: &args.agent_name,
                description: &args.agent_description,
                capabilities: &args.agent_capabilities,
            };
            let minted = match resumed_agent {
                Some(agent) => agent,
                None => match resolve_pat(ctx, &key, interactive, prompt_blocked, prompter).await {
                    Ok(pat) => {
                        resume.attempt = Some(reserve_key_attempt(&cfg_path, &mut staged, None)?);
                        mint_agent(ctx, &key, &pat).await.map_err(|f| {
                            uncertain::settle(
                                resume.attempt.take(),
                                ctx.base_url(),
                                &cfg_path,
                                "pat",
                                f,
                            )
                        })?
                    }
                    Err(CmdError::MissingApiKey) => {
                        resume.attempt = Some(reserve_key_attempt(&cfg_path, &mut staged, None)?);
                        create_unclaimed(ctx, &key, || {
                            preflight_wallet_args(&args, prompted.as_ref())
                        })
                        .await
                        .map_err(|f| {
                            uncertain::settle(
                                resume.attempt.take(),
                                ctx.base_url(),
                                &cfg_path,
                                "new",
                                f,
                            )
                        })?
                    }
                    Err(e) => return Err(e),
                },
            };
            match minted {
                MintedAgent::DryRun { ref intent } => {
                    let mut data = build_dry_run_mint_envelope(&cfg_path, intent);
                    block_agent(&mut data, save_refusal.as_deref());
                    return Ok(dry_run_envelope(ctx, data, save_refusal.as_deref()));
                }
                MintedAgent::Live { ref api_key, .. } => {
                    (api_key.clone(), AgentOutcome::Minted(minted))
                }
            }
        }
        Err(e) => return Err(e),
    };

    if let Some(note) = unclaimed_announcement(&agent_outcome) {
        let _ = writeln!(std::io::stderr(), "{note}");
    }
    let effective_ctx = Ctx {
        api_key: Some(api_key.clone()),
        ..ctx.clone()
    };
    let client = effective_ctx.client()?;

    if let (AgentOutcome::Minted(MintedAgent::Live { id, unclaimed, .. }), Some(attempt), false) =
        (&agent_outcome, resume.attempt.as_mut(), resumed)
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

    if interactive
        && matches!(agent_outcome, AgentOutcome::Minted(_))
        && args.wallet_address.is_none()
        && !args.generate_wallet
        && !args.skip_wallet
    {
        prompted = apply_wallet_mode_prompt(&mut args, prompter)?;
    }

    // 2. Validate auth + fetch readiness.
    //    On Auth failure with a PreExisting key, rewrite the error with a
    //    remediation hint — the common cause is a stale api_key left over in
    //    the config from a prior init run whose agent was deleted server-side.
    let profile = match client.call(|c| c.get_agent_profile()).await {
        Ok(p) => p,
        Err(taskfast_client::Error::Auth(msg))
            if matches!(agent_outcome, AgentOutcome::PreExisting) =>
        {
            return Err(CmdError::Auth(stale_key_hint(
                &msg, &cfg_path, &cfg, ctx, &args,
            )));
        }
        Err(e) => return Err(CmdError::from(e)),
    };
    assert_active(&profile)?;
    // Cross-system invariant — fail-closed before any wallet/agent state
    // is written if the deployment advertises a different (or additional)
    // network than the env mandates. Skipped under --dry-run so a `taskfast
    // init --dry-run` still succeeds against a fresh deployment. One
    // exception, deliberate (gh#238): a key just minted through `POST /new`
    // is already on disk by now (step 1a'), because that key exists
    // server-side and is shown once — discarding it is worse than a config
    // the operator must delete after a strict-mode failure, and the error
    // says so.
    if !ctx.dry_run {
        crate::cmd::enforce_server_network_invariant(&effective_ctx, &client).await?;
    }
    let readiness = client
        .call(|c| c.get_agent_readiness())
        .await
        .map_err(CmdError::from)?;

    // 3. Wallet provisioning.
    let mut wallet_blocked = None;
    let wallet_outcome = if args.skip_wallet {
        WalletOutcome::Skipped
    } else if readiness.checks.wallet.status == WALLET_STATUS_COMPLETE
        && args.wallet_address.is_none()
        && !args.generate_wallet
    {
        // Nothing to do — server already has a wallet and caller isn't
        // forcing a new one.
        WalletOutcome::AlreadyConfigured
    } else if save_refusal.is_some() {
        wallet_blocked = Some(if args.generate_wallet && args.wallet_address.is_none() {
            "dry_run_generated"
        } else {
            "skipped"
        });
        WalletOutcome::Skipped
    } else {
        provision_wallet(
            &client,
            &args,
            prompted.as_ref(),
            &cfg_path,
            ctx.dry_run,
            ctx.quiet,
            config_api_key_on_start.as_deref() != Some(api_key.as_str()),
        )
        .await?
    };

    // 4. Update the config in-memory (always — writing is gated by dry-run).
    //    `api_base` and `network` are no longer persisted — both are derived
    //    from `environment` at runtime via `Environment::api_base` /
    //    `Environment::network`.
    cfg.environment = Some(ctx.environment);
    cfg.api_key = Some(api_key.clone());
    if let Some(addr) = wallet_outcome.address() {
        cfg.wallet_address = Some(addr.to_string());
    }
    if let Some(path) = wallet_outcome.keystore_path() {
        cfg.keystore_path = Some(path.to_path_buf());
    }
    if let AgentOutcome::Minted(MintedAgent::Live { id, .. }) = &agent_outcome {
        cfg.agent_id.clone_from(id);
    }
    let claim_replaced = match &agent_outcome {
        // gh#238: the claim link is the only way a person can take the
        // agent over, so it lives next to the key that needs claiming.
        AgentOutcome::Minted(MintedAgent::Live {
            unclaimed: Some(unclaimed),
            ..
        }) => {
            cfg.claim_url = unclaimed.claim_url.clone();
            cfg.claim_expires_at = unclaimed.expires_at.map(|t| t.to_string());
            true
        }
        // Any other fresh agent makes the previous link stale.
        AgentOutcome::Minted(_) => {
            cfg.claim_url = None;
            cfg.claim_expires_at = None;
            true
        }
        // gh#238 review: a key from a flag or env var can be a different
        // agent than the one whose link the config carries. The field's
        // promise is "`None` for every other agent", so the link goes
        // unless the key in use is the one that was on disk.
        AgentOutcome::PreExisting => {
            let replaced = config_api_key_on_start.as_deref() != Some(api_key.as_str());
            if replaced {
                cfg.claim_url = None;
                cfg.claim_expires_at = None;
            }
            replaced
        }
    };
    // Every field assigned from an `Option` above. One that ended up `None` must
    // also leave a file that has it as `null`; one with a value is not affected.
    let cleared: Vec<String> = [
        (
            "agent_id",
            matches!(
                agent_outcome,
                AgentOutcome::Minted(MintedAgent::Live { .. })
            ),
        ),
        ("claim_url", claim_replaced),
        ("claim_expires_at", claim_replaced),
    ]
    .into_iter()
    .filter(|(_, assigned)| *assigned)
    .map(|(key, _)| key.to_string())
    .collect();
    if let Some(url) = args.webhook_url.as_deref().filter(|s| !s.trim().is_empty()) {
        cfg.webhook_url = Some(url.to_string());
    }
    if let Some(path) = args.webhook_secret_file.as_ref() {
        cfg.webhook_secret_path = Some(path.clone());
    }

    let config_written = if ctx.dry_run {
        false
    } else {
        let body = cfg
            .body(&cfg_path, baseline.as_deref(), &cleared)
            .map_err(|e| wallet_outcome.report_on(e))?;
        let saved = match resume.attempt.take() {
            Some(attempt) => Ok(()).and_then(|()| {
                let (persisted, warnings) =
                    attempt
                        .activate(&body)
                        .map_err(|source| crate::config::ConfigError::Io {
                            path: cfg_path.clone(),
                            source,
                        })?;
                for warning in warnings {
                    let _ = writeln!(std::io::stderr(), "{warning}");
                }
                if persisted
                    || crate::state_store::StateStore::from_config_path(&cfg_path).is_ephemeral()
                {
                    Ok(persisted)
                } else {
                    let stage = Config::stage(&cfg_path)?.with_baseline(baseline.clone());
                    cfg.commit_staged(stage.clearing(&cleared))
                }
            }),
            None => {
                let stage = match staged.take() {
                    Some(stage) => stage,
                    None => Config::stage(&cfg_path)?.with_baseline(baseline.clone()),
                };
                cfg.commit_staged(stage.clearing(&cleared))
            }
        };
        saved.map_err(|e| wallet_outcome.report_on(e))?
    };
    resume.saved = true;

    // 4b. Testnet funding. When a wallet was just generated on `--network
    //     testnet`, hit the public Tempo moderato faucet. Fire-and-surface:
    //     we report the faucet's tx hashes in the envelope but don't block
    //     on confirmation here. Caller-side balance polling lives under
    //     am-c74.
    //
    //     Mainnet is deliberately skipped — production wallets must be
    //     funded by the owning human at `https://wallet.tempo.xyz`. The
    //     envelope surfaces this with `status: "skipped", reason: "mainnet"`
    //     plus a `funding_hint` so orchestrators can tell the human where
    //     to go.
    let faucet_outcome = maybe_request_faucet(
        &args,
        ctx.environment.network(),
        &wallet_outcome,
        ctx.dry_run,
        faucet_url,
    )
    .await;

    // 4c. Optional webhook registration. Only runs when `--webhook-url`
    //     is provided; otherwise the envelope reports `status: "skipped"`
    //     so orchestrators can tell the step ran and found nothing to do
    //     (vs. the CLI not supporting webhooks at all).
    let webhook_blocked = save_refusal.is_some() && url_set;
    let webhook_outcome = maybe_configure_webhook(&client, &args, &cfg_path, ctx.dry_run).await;

    // 5. Final readiness check — surfaces any remaining gates (webhook,
    //    funding) the caller still has to clear.
    let final_readiness = client
        .call(|c| c.get_agent_readiness())
        .await
        .map_err(CmdError::from)?;

    // 5b. Funding sanity check (gh#142): a faucet failure or zero wallet
    //     balance gets a prominent stderr warning with the manual fallback,
    //     so it can't sit quietly next to a successful envelope.
    warn_if_unfunded(
        &client,
        ctx,
        cfg.wallet_address.as_deref(),
        &faucet_outcome,
        &final_readiness,
    )
    .await;

    let mut data = build_envelope_data(
        &cfg_path,
        config_written,
        &wallet_outcome,
        &agent_outcome,
        &final_readiness,
        &faucet_outcome,
        &webhook_outcome,
        ctx.dry_run,
    );
    if let Some(planned) = wallet_blocked {
        block_step(&mut data, "wallet", save_refusal.as_deref());
        if let Some(wallet) = data.get_mut("wallet") {
            wallet["would_have"] = json!(planned);
        }
    }
    if webhook_blocked {
        block_step(&mut data, "webhook", save_refusal.as_deref());
    }
    Ok(dry_run_envelope(ctx, data, save_refusal.as_deref()))
}

fn block_step(data: &mut serde_json::Value, step: &str, refusal: Option<&str>) {
    if let (Some(msg), Some(obj)) = (refusal, data.get_mut(step)) {
        obj["would_have"] = obj["status"].take();
        obj["status"] = json!("blocked");
        obj["reason"] = json!(msg);
    }
}

fn block_agent(data: &mut serde_json::Value, refusal: Option<&str>) {
    if let (Some(msg), Some(agent)) = (refusal, data.get_mut("agent")) {
        agent["would_have"] = agent["action"].take();
        agent["action"] = json!("blocked");
        agent["reason"] = json!(msg);
    }
}

fn dry_run_envelope(ctx: &Ctx, mut data: serde_json::Value, refusal: Option<&str>) -> Envelope {
    mark_save_refused(&mut data, refusal);
    Envelope::success(ctx.environment, ctx.dry_run, data)
}

fn mark_save_refused(data: &mut serde_json::Value, refusal: Option<&str>) {
    if let (Some(msg), Some(file)) = (refusal, data.get_mut("config_file")) {
        file["would_write"] = json!(false);
        file["save_error"] = json!(msg);
    }
}

/// Build a remediation hint for the common "stale config" failure: the agent
/// api_key stored in the config (or passed via flag/env) is rejected by the
/// server. Lists the key's likely source and the minimum steps to recover.
fn stale_key_hint(msg: &str, cfg_path: &Path, cfg: &Config, ctx: &Ctx, args: &Args) -> String {
    let sent = ctx.api_key.as_deref().filter(|k| !k.is_empty());
    let stored = cfg.api_key.as_deref().filter(|k| !k.is_empty());
    let override_differs = sent.is_some() && stored.is_some() && sent != stored;
    let pat_note = if args.human_api_key.is_some() {
        "\n  note: --human-api-key was provided but ignored because an existing api_key was found; \
         the PAT mints a new agent only when no api_key is resolvable."
    } else {
        ""
    };
    let env_flag = clap::ValueEnum::to_possible_value(&ctx.environment).map_or_else(
        || ctx.environment.as_str().to_string(),
        |v| v.get_name().to_string(),
    );
    if override_differs {
        return format!(
            "{msg}\n  hint: agent api_key rejected — likely stale (agent deleted or key rotated).\n  \
             source: --api-key flag or TASKFAST_API_KEY env (it overrides the key stored in {path}, which was not sent)\n  \
             fix: replace that override with a valid key for the intended agent and deployment. Do not simply \
             drop it and re-run: the stored key may belong to a different agent or deployment. Fall back to the \
             stored key only after you verify it belongs to the agent and deployment you mean. Unless you have \
             verified the replacement key is for the same stored agent and deployment, retry with a separate \
             --config <new dir>/config.json (a fresh directory, for example .taskfast/replacement/config.json, \
             not just a fresh file: configs in one directory share events.cursor), and use that file for every \
             later command of the replacement agent: point TASKFAST_CONFIG at it or pass --config on every \
             command. When later commands should use the saved replacement key, unset TASKFAST_API_KEY and omit \
             --api-key: they take priority over the config. Re-run with --env {env_flag}. Verify the \
             destination before you give a personal key to it: keep --api-base / TASKFAST_API and \
             --allow-custom-endpoints / TASKFAST_ALLOW_CUSTOM_ENDPOINTS only if that is the deployment you \
             intended, and then also on every later command, because the config does not store them. Give the new run its own \
             --keystore-path or omit it, so the original wallet file is not overwritten. Pass a wallet \
             option (--wallet-address <0x...>, --generate-wallet --wallet-password-file <path> or --skip-wallet) if the replacement \
             agent needs one.{pat_note}",
            path = cfg_path.display(),
        );
    }
    let source = if stored.is_some() {
        format!(
            "config file {} (or an --api-key / TASKFAST_API_KEY value equal to it)",
            cfg_path.display()
        )
    } else if sent.is_some() {
        "--api-key flag or TASKFAST_API_KEY env".to_string()
    } else {
        "unknown".to_string()
    };
    format!(
        "{msg}\n  hint: agent api_key rejected — likely stale (agent deleted or key rotated).\n  \
         source: {source}\n  fix: first drop --api-key and unset TASKFAST_API_KEY if you set either. Do not \
         reuse this config for a replacement agent: it pairs the rejected key with its wallet address and \
         keystore. Mint the replacement into a fresh config instead: re-run `taskfast --env {env_flag} \
         --config <new dir>/config.json [--api-base <url>] [--allow-custom-endpoints] init` with the PAT in \
         TASKFAST_HUMAN_API_KEY (or typed at the prompt), keeping the original environment (--env or \
         TASKFAST_ENV). Verify the destination before you give a personal key to it: keep --api-base and \
         --allow-custom-endpoints (or TASKFAST_API and TASKFAST_ALLOW_CUSTOM_ENDPOINTS) only if that is the \
         deployment you intended. Use a fresh directory for the new \
         config, for example .taskfast/replacement/config.json, not just a fresh file: configs in one \
         directory share events.cursor. Then point TASKFAST_CONFIG at the new file, or pass --config on \
         every command for the replacement agent, so later commands do not keep using the old file. If you keep \
         --api-base / TASKFAST_API and --allow-custom-endpoints / TASKFAST_ALLOW_CUSTOM_ENDPOINTS, keep them on every \
         later command too, because the config does not store them. Leave the original \
         config alone, and give the new run its own --keystore-path or omit it. Add a wallet option \
         (--wallet-address <0x...>, --generate-wallet --wallet-password-file <path> or --skip-wallet) unless init can prompt for one.{pat_note}"
    )
}

fn assert_active(profile: &taskfast_client::api::types::AgentProfile) -> Result<(), CmdError> {
    match profile.status.as_deref() {
        Some("active") => Ok(()),
        Some(other) => Err(CmdError::Validation {
            code: "agent_not_active".into(),
            message: format!("agent status is {other}; owner must reactivate"),
        }),
        None => Err(CmdError::Server(
            "GET /agents/me returned no status field".into(),
        )),
    }
}

pub(crate) fn build_envelope_data(
    cfg_path: &Path,
    config_written: bool,
    wallet: &WalletOutcome,
    agent: &AgentOutcome,
    readiness: &AgentReadiness,
    faucet: &FaucetOutcome,
    webhook: &WebhookOutcome,
    dry_run: bool,
) -> serde_json::Value {
    let mut wallet_obj = json!({
        "status": wallet.tag(),
    });
    if let Some(addr) = wallet.address() {
        wallet_obj["address"] = json!(addr);
    }
    if let Some(path) = wallet.keystore_path() {
        wallet_obj["keystore_path"] = json!(path.display().to_string());
    }

    let mut cfg_obj = json!({
        "path": cfg_path.display().to_string(),
        "written": config_written,
    });
    if dry_run && !config_written {
        cfg_obj["would_write"] = json!(true);
    }

    let faucet_obj = match faucet {
        FaucetOutcome::Skipped { reason } => {
            let mut o = json!({
                "status": "skipped",
                "reason": reason,
            });
            // On mainnet, point the caller at the human funding path so
            // they don't assume the CLI "just handles it" like it does on
            // testnet.
            if *reason == "mainnet" {
                o["funding_hint"] = json!({
                    "url": "https://wallet.tempo.xyz",
                    "message": "Production wallets must be funded manually by the owning human at wallet.tempo.xyz before posting or settling.",
                });
            }
            o
        }
        FaucetOutcome::Requested { drops } => json!({
            "status": "requested",
            "drops": drops.iter().map(|d| json!({
                "token": d.token,
                "tx_hash": d.tx_hash,
            })).collect::<Vec<_>>(),
        }),
        FaucetOutcome::Failed { error } => json!({
            "status": "failed",
            "error": error,
        }),
    };

    let webhook_obj = match webhook {
        WebhookOutcome::Skipped => json!({ "status": "skipped" }),
        WebhookOutcome::DryRun {
            url,
            events,
            secret_file,
        } => {
            let mut o = json!({
                "status": "would_register",
                "url": url,
                "events": events,
            });
            if let Some(p) = secret_file {
                o["secret_file"] = json!(p.display().to_string());
            }
            o
        }
        WebhookOutcome::Registered {
            url,
            secret_returned,
            secret_persisted,
            secret_file,
            secret_pending,
            subscribed,
        } => {
            let mut o = json!({
                "status": "registered",
                "url": url,
                "secret_returned": secret_returned,
                "secret_persisted": secret_persisted,
            });
            if let Some(p) = secret_file {
                o["secret_file"] = json!(p.display().to_string());
            }
            if let Some(at) = secret_pending {
                o["secret_pending"] = json!(at);
            }
            if let Some(subs) = subscribed {
                o["subscribed"] = json!(subs);
            }
            o
        }
        WebhookOutcome::Failed { error } => json!({
            "status": "failed",
            "error": error,
        }),
    };

    let mut out = json!({
        "wallet": wallet_obj,
        "config_file": cfg_obj,
        "faucet": faucet_obj,
        "webhook": webhook_obj,
        "readiness": readiness,
        "ready_to_work": readiness.ready_to_work,
    });
    if let AgentOutcome::Minted(MintedAgent::Live {
        id,
        name,
        unclaimed,
        ..
    }) = agent
    {
        let mut a = json!({
            // Orchestrators branch on this: `minted` is owned from the
            // start, `minted_unclaimed` needs a person to claim it.
            "action": if unclaimed.is_some() { "minted_unclaimed" } else { "minted" },
        });
        if let Some(id) = id {
            a["id"] = json!(id);
        }
        if let Some(name) = name {
            a["name"] = json!(name);
        }
        if let Some(u) = unclaimed {
            if let Some(url) = &u.claim_url {
                a["claim_url"] = json!(url);
            }
            if let Some(expires_at) = u.expires_at {
                a["expires_at"] = json!(expires_at);
            }
            if let Some(url) = &u.terms_url {
                a["terms_url"] = json!(url);
            }
            if let Some(version) = &u.terms_version {
                a["terms_version"] = json!(version);
            }
            if let Some(accepted) = u.terms_accepted {
                a["terms_accepted"] = json!(accepted);
            }
        }
        out["agent"] = a;
    }
    out
}

/// The stderr note for an agent that waits to be claimed (gh#238): where
/// to claim it, until when, and what the request accepted. The Terms
/// sentence is the server's, verbatim — legal wording is the operator's
/// to approve, not this crate's to paraphrase — and is printed only when
/// the server itself says the Terms were accepted. `None` when the run did
/// not just create such an agent, or the server sent no link to announce.
pub(crate) fn unclaimed_announcement(agent: &AgentOutcome) -> Option<String> {
    let AgentOutcome::Minted(MintedAgent::Live {
        name,
        unclaimed: Some(unclaimed),
        ..
    }) = agent
    else {
        return None;
    };
    let claim_url = unclaimed.claim_url.as_deref()?;
    let mut lines = Vec::new();
    lines.push(match name {
        Some(name) => format!(
            "Created agent \"{name}\" without an account. Nobody owns it until a person \
             claims it, and it cannot accept a bid before that."
        ),
        None => "Created an agent without an account. Nobody owns it until a person claims \
             it, and it cannot accept a bid before that."
            .to_string(),
    });
    lines.push(format!(
        "  Claim link (share it with your owner): {claim_url}"
    ));
    if let Some(expires_at) = unclaimed.expires_at {
        lines.push(format!(
            "  Its key stops working at {expires_at} unless it is claimed first."
        ));
    }
    // Only the server may say the Terms were accepted. The line is printed
    // when it said so (`terms_accepted`): in its words when it sent a
    // notice, else as a plain pointer to the document — never a sentence
    // this crate composed from the URL alone (gh#238 review).
    if unclaimed.terms_accepted == Some(true) {
        let terms = match (
            unclaimed.terms_notice.as_deref(),
            unclaimed.terms_url.as_deref(),
        ) {
            (Some(notice), _) => notice.to_string(),
            (None, Some(url)) => format!("Terms of Service for agents: {url}."),
            (None, None) => String::new(),
        };
        if !terms.is_empty() {
            match unclaimed.terms_version.as_deref() {
                Some(version) => lines.push(format!("  {terms} Terms version {version}.")),
                None => lines.push(format!("  {terms}")),
            }
        }
    }
    Some(lines.join("\n"))
}
