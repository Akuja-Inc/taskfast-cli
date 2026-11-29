// SPDX-License-Identifier: MIT
//! `taskfast events schema` — fetch the AsyncAPI 2.6 spec for the event stream.
//!
//! The spec is generated at server boot from the canonical
//! `WebhookDelivery.build_payload/2` registry (see
//! `lib/task_fast_web/async_api.ex`) so there is exactly one source of
//! truth for the 13 event types. `--event <name>` narrows the output to
//! one message schema; default prints the full document.

use clap::Parser;
use serde_json::json;

use super::super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;

use taskfast_client::TaskFastClient;

#[derive(Debug, Parser)]
pub struct SchemaArgs {
    /// Restrict output to a single event type's message schema.
    /// Name matches the AsyncAPI `components.messages.<Camel>` key
    /// (e.g. `TaskAssigned`, `BidAccepted`).
    #[arg(long)]
    pub event: Option<String>,
}

pub async fn run(ctx: &Ctx, args: SchemaArgs) -> CmdResult {
    let spec = TaskFastClient::anonymous(ctx.base_url())?
        .get_asyncapi_raw()
        .await?;

    let data = match args.event {
        None => spec,
        Some(ref key) => spec
            .get("components")
            .and_then(|c| c.get("messages"))
            .and_then(|m| m.get(key))
            .cloned()
            .ok_or_else(|| CmdError::Validation {
                code: "unknown_event".into(),
                message: format!(
                    "no message named {key:?} in components.messages — run without --event to list all"
                ),
            })
            .map(|msg| json!({ "event": key, "message": msg }))?,
    };

    Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
}
