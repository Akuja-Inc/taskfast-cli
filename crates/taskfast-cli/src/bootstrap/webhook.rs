// SPDX-License-Identifier: MIT
use std::path::{Path, PathBuf};

use taskfast_client::TaskFastClient;

use crate::cmd::init::Args;

/// Outcome of the optional webhook step. `Skipped` is the default when
/// `--webhook-url` wasn't passed; the remaining variants mirror the
/// shell-script states (`registered`, `registered + subscribed`,
/// `would_register`).
#[cfg_attr(test, derive(Debug))]
pub(crate) enum WebhookOutcome {
    Skipped,
    DryRun {
        url: String,
        events: Vec<String>,
        secret_file: Option<PathBuf>,
    },
    Registered {
        url: String,
        secret_returned: bool,
        secret_persisted: bool,
        secret_file: Option<PathBuf>,
        secret_pending: Option<String>,
        subscribed: Option<Vec<String>>,
    },
    Failed {
        error: String,
    },
}

/// Resolve the final event subscription list for `taskfast init
/// --webhook-url`. Precedence: explicit `--webhook-event` flags win
/// outright; absent-events + `--no-default-events` yields an empty list
/// (URL-only registration); absent-events + default path fans out to
/// the 9-event worker default (`webhook::DEFAULT_WORKER_EVENTS`). Shared
/// between the live subscription path and the `--dry-run` envelope so
/// the preview never diverges from what would be pushed.
pub(crate) fn resolve_webhook_events(args: &Args) -> Vec<String> {
    if !args.webhook_events.is_empty() {
        return args.webhook_events.clone();
    }
    if args.no_default_events {
        return Vec::new();
    }
    crate::cmd::webhook::DEFAULT_WORKER_EVENTS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

pub(crate) async fn maybe_configure_webhook(
    client: &TaskFastClient,
    args: &Args,
    config_path: &Path,
    dry_run: bool,
) -> WebhookOutcome {
    let Some(url) = args.webhook_url.as_deref().filter(|s| !s.trim().is_empty()) else {
        return WebhookOutcome::Skipped;
    };
    let events = resolve_webhook_events(args);
    if dry_run {
        return WebhookOutcome::DryRun {
            url: url.to_string(),
            events,
            secret_file: args.webhook_secret_file.clone(),
        };
    }
    match crate::cmd::webhook::provision_webhook(
        client,
        url,
        args.webhook_secret_file.as_deref(),
        config_path,
        &events,
    )
    .await
    {
        Ok(outcome) => WebhookOutcome::Registered {
            url: outcome.url,
            secret_returned: outcome.secret_returned,
            secret_persisted: outcome.secret_persisted,
            secret_file: outcome.secret_file,
            secret_pending: outcome.secret_pending,
            subscribed: outcome.subscribed,
        },
        Err(e) => WebhookOutcome::Failed {
            error: e.to_string(),
        },
    }
}
