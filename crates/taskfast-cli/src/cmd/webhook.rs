// SPDX-License-Identifier: MIT
//! `taskfast webhook` — configure, test, subscribe, inspect, delete.
//!
//! Replaces `scripts/webhook-setup.sh`. All HTTP work lives in
//! `taskfast_agent::webhooks`; this module is the thin clap + envelope
//! layer.
//!
//! # Secret-file contract
//!
//! The platform returns the signing secret exactly once (see
//! `spec/openapi.yaml:2264-2269`). `register` persists it to
//! `--secret-file` with mode `0600` on unix. If the server returns a
//! null secret (idempotent PUT on existing config), we leave any
//! existing secret file untouched — never silently truncate a
//! persisted secret the caller may still rely on.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use serde_json::json;

use super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;

use taskfast_client::api::types::{WebhookConfigRequest, WebhookSubscriptionsUpdate};

/// Default subscription set for a fresh worker. Matches the list
/// `scripts/webhook-setup.sh` hard-coded. Kept here only as a
/// convenience default for `subscribe --default-events`; the
/// authoritative list lives on the server and is surfaced by
/// `webhook subscribe --list` (via `GET /webhooks/subscriptions`).
pub const DEFAULT_WORKER_EVENTS: &[&str] = &[
    "task_assigned",
    "bid_accepted",
    "bid_rejected",
    "pickup_deadline_warning",
    "payment_held",
    "payment_disbursed",
    "dispute_resolved",
    "review_received",
    "message_received",
];

#[derive(Debug, Subcommand)]
pub enum Command {
    /// PUT /agents/me/webhooks — create or update the endpoint. On first
    /// creation the server returns the HMAC signing secret; pass
    /// `--secret-file` to persist it (chmod 600).
    Register(RegisterArgs),
    /// POST /agents/me/webhooks/test — ask the platform to deliver a
    /// signed test event and report the receipt.
    Test,
    /// PUT /agents/me/webhooks/subscriptions — replace the subscribed
    /// event list.
    Subscribe(SubscribeArgs),
    /// GET /agents/me/webhooks — current config (secret always null).
    Get,
    /// DELETE /agents/me/webhooks — unsubscribe this agent.
    Delete,
}

#[derive(Debug, Parser)]
pub struct RegisterArgs {
    /// HTTPS URL the platform will POST events to.
    #[arg(long)]
    pub url: String,

    /// Path to persist the signing secret when the server returns one.
    /// On unix the file is chmod'd to 0600. Existing files are
    /// overwritten only when a fresh secret is present; a null secret
    /// (idempotent re-register) leaves the file untouched.
    #[arg(long)]
    pub secret_file: Option<PathBuf>,

    /// Subscribe to an event type. Repeat to pass multiple. Optional —
    /// `taskfast webhook subscribe` can be run separately. Bypasses
    /// the subscription step when omitted.
    #[arg(long = "event", value_name = "EVENT")]
    pub events: Vec<String>,
}

#[derive(Debug, Parser)]
pub struct SubscribeArgs {
    /// Event type to subscribe to. Repeat to pass multiple. Mutually
    /// exclusive with `--default-events` and `--list`.
    #[arg(long = "event", value_name = "EVENT", conflicts_with_all = ["default_events", "list"])]
    pub events: Vec<String>,

    /// Subscribe to the built-in worker default set (see
    /// `DEFAULT_WORKER_EVENTS`). Convenience shortcut so orchestrators
    /// don't have to hard-code the list.
    #[arg(long, conflicts_with_all = ["events", "list"])]
    pub default_events: bool,

    /// Just list currently-subscribed + available event types; no
    /// mutation.
    #[arg(long, conflicts_with_all = ["events", "default_events"])]
    pub list: bool,
}

pub async fn run(ctx: &Ctx, cmd: Command) -> CmdResult {
    match cmd {
        Command::Register(args) => register(ctx, args).await,
        Command::Test => test(ctx).await,
        Command::Subscribe(args) => subscribe(ctx, args).await,
        Command::Get => get(ctx).await,
        Command::Delete => delete(ctx).await,
    }
}

/// Result of multi-step webhook provisioning (PUT /webhooks, secret persistence, PUT /subscriptions).
#[derive(Debug, Clone)]
pub struct WebhookProvisionOutcome {
    pub url: String,
    pub secret_returned: bool,
    pub secret_persisted: bool,
    pub secret_file: Option<PathBuf>,
    pub secret_pending: Option<String>,
    pub subscribed: Option<Vec<String>>,
}

fn say(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// Orchestrate the multi-step webhook provisioning flow:
/// 1. Configure the webhook endpoint via `PUT /agents/me/webhooks`.
/// 2. Persist the returned secret (if any and if path provided) through a file reserved before the request, with mode 0600.
/// 3. Replace subscriptions via `PUT /agents/me/webhooks/subscriptions` if non-empty events provided.
pub async fn provision_webhook(
    client: &taskfast_client::TaskFastClient,
    url: &str,
    secret_file: Option<&std::path::Path>,
    config_path: &std::path::Path,
    events: &[String],
) -> Result<WebhookProvisionOutcome, CmdError> {
    let attempt = crate::state_store::StateStore::from_config_path(config_path)
        .reserve_secret(secret_file)
        .map_err(|e| {
            let at = secret_file.map_or_else(String::new, |p| format!(" {}", p.display()));
            CmdError::Usage(format!("write secret{at}: {e}"))
        })?;
    attempt.notes().iter().for_each(|note| say(note));
    let body = WebhookConfigRequest {
        url: url.to_string(),
        secret: None,
        // Per spec, `events` here is informational — the server tracks
        // subscriptions independently via the /subscriptions endpoint.
        // Left empty on PUT so re-registering the URL doesn't clobber
        // a carefully-curated subscription list.
        events: None,
    };
    let cfg = client
        .call(|c| c.configure_webhook(&body))
        .await
        .map_err(CmdError::from)?;

    let (secret_persisted, secret_pending) = match cfg.secret.as_deref() {
        Some(secret) => {
            let saved = attempt.save(secret).map_err(|e| {
                say(&e.to_string());
                CmdError::Usage(e.to_string())
            })?;
            saved.warnings.iter().for_each(|w| say(w));
            if let Some(at) = &saved.pending {
                say(&format!("the webhook secret is kept at {at}"));
            }
            (saved.persisted, saved.pending)
        }
        None => (false, None),
    };

    let subscribed = if events.is_empty() {
        None
    } else {
        let update = subscriptions_update(events);
        let subs = client
            .call(|c| c.update_webhook_subscriptions(&update))
            .await
            .map_err(CmdError::from)?;
        Some(subs.subscribed_event_types)
    };

    Ok(WebhookProvisionOutcome {
        url: cfg.url,
        secret_returned: cfg.secret.is_some(),
        secret_persisted,
        secret_file: secret_file.map(std::path::Path::to_path_buf),
        secret_pending,
        subscribed,
    })
}

async fn register(ctx: &Ctx, args: RegisterArgs) -> CmdResult {
    if args.url.trim().is_empty() {
        return Err(CmdError::Usage("--url must not be empty".into()));
    }

    if let Some(secret) = args.secret_file.as_deref() {
        use crate::bootstrap::refuse_alias;
        refuse_alias(("--secret-file", secret), ("--config", &ctx.config_path))?;
        if let Some(key) =
            crate::cmd::wallet_args::resolve_keystore_path(None, ctx.keystore_path.as_deref())
        {
            refuse_alias(("--secret-file", secret), ("--keystore-path", &key))?;
        }
    }
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_register",
                "url": args.url,
                "events": args.events,
                "secret_file": args.secret_file.as_ref().map(|p| p.display().to_string()),
            }),
        ));
    }

    let client = ctx.client()?;
    let outcome = provision_webhook(
        &client,
        &args.url,
        args.secret_file.as_deref(),
        &ctx.config_path,
        &args.events,
    )
    .await?;

    let mut data = json!({
        "action": "registered",
        "url": outcome.url,
        "secret_returned": outcome.secret_returned,
        "secret_persisted": outcome.secret_persisted,
    });
    if let Some(path) = outcome.secret_file.as_ref() {
        data["secret_file"] = json!(path.display().to_string());
    }
    if let Some(at) = outcome.secret_pending {
        data["secret_pending"] = json!(at);
    }
    if let Some(subscribed) = outcome.subscribed {
        data["subscription"] = json!({
            "subscribed": subscribed,
        });
    }
    Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
}

async fn test(ctx: &Ctx) -> CmdResult {
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({ "action": "would_test" }),
        ));
    }
    let client = ctx.client()?;
    let receipt = client
        .call(|c| c.test_webhook())
        .await
        .map_err(CmdError::from)?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "success": receipt.success,
            "status_code": receipt.status_code,
            "message": receipt.message,
        }),
    ))
}

fn subscriptions_update(events: &[String]) -> WebhookSubscriptionsUpdate {
    WebhookSubscriptionsUpdate {
        subscribed_event_types: events.to_vec(),
    }
}

async fn subscribe(ctx: &Ctx, args: SubscribeArgs) -> CmdResult {
    let client = ctx.client()?;

    if args.list {
        let subs = client
            .call(|c| c.get_webhook_subscriptions())
            .await
            .map_err(CmdError::from)?;
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "subscribed": subs.subscribed_event_types,
                "available": subs.available_event_types,
            }),
        ));
    }

    let events: Vec<String> = if args.default_events {
        DEFAULT_WORKER_EVENTS
            .iter()
            .map(|e| (*e).to_string())
            .collect()
    } else if !args.events.is_empty() {
        args.events.clone()
    } else {
        return Err(CmdError::Usage(
            "pass --event <NAME> (repeatable), --default-events, or --list".into(),
        ));
    };

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_subscribe",
                "events": events,
            }),
        ));
    }

    let update = subscriptions_update(&events);
    let subs = client
        .call(|c| c.update_webhook_subscriptions(&update))
        .await
        .map_err(CmdError::from)?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "subscribed": subs.subscribed_event_types,
            "available": subs.available_event_types,
        }),
    ))
}

async fn get(ctx: &Ctx) -> CmdResult {
    let client = ctx.client()?;
    let cfg = client
        .call(|c| c.get_webhook_config())
        .await
        .map_err(CmdError::from)?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "url": cfg.url,
            "events": cfg.events,
            "created_at": cfg.created_at,
            "updated_at": cfg.updated_at,
        }),
    ))
}

async fn delete(ctx: &Ctx) -> CmdResult {
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({ "action": "would_delete" }),
        ));
    }
    let client = ctx.client()?;
    client
        .call(|c| c.delete_webhook_config())
        .await
        .map_err(CmdError::from)?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "action": "deleted" }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_worker_events_match_shell_script_list() {
        // Pin the list: this is the one documented in SKILL.md /
        // BOOT.md and callers may rely on the exact set.
        assert_eq!(
            DEFAULT_WORKER_EVENTS,
            &[
                "task_assigned",
                "bid_accepted",
                "bid_rejected",
                "pickup_deadline_warning",
                "payment_held",
                "payment_disbursed",
                "dispute_resolved",
                "review_received",
                "message_received",
            ]
        );
    }
}
