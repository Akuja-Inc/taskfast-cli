// SPDX-License-Identifier: MIT
//! Submitting a task draft whose fee transfer is already sent.
//!
//! `post` and `taskfast fee submit-draft` share [`submit_draft`]. Only the
//! submit of the same draft with the same hash repeats (the server keys it on
//! the draft); nothing here prepares, signs or pays.
//!
//! [`FeeCommand`] wraps the exhaustive public [`fee::Command`] so adding
//! `submit-draft` is not a semver break.

use std::future::Future;
use std::time::Duration;

use alloy_primitives::B256;
use clap::{Parser, Subcommand};
use serde_json::json;
use taskfast_client::api::types::{TaskDraftSubmitRequest, TaskDraftSubmitRequestSignature};
use taskfast_client::retry::{Retry, Step};
use taskfast_client::{Error as ClientError, TaskFastClient};
use tokio::time::Instant;
use uuid::Uuid;

use super::{fee, CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;

const SUBMIT_RETRY: Retry = Retry {
    base: Duration::from_secs(1),
    cap: Duration::from_secs(8),
    max_retries: None,
    max_hint: Duration::from_secs(45),
};

/// No repeat starts later than this after the command started, so a `post`
/// reports well before the 120 s an agent kit gives it.
const SUBMIT_BUDGET: Duration = Duration::from_secs(45);

/// `taskfast fee` verbs: `submit-draft` plus every verb of the unchanged
/// [`fee::Command`].
#[derive(Debug, Subcommand)]
pub enum FeeCommand {
    /// Poster: submit a draft whose fee is already paid. Signs and pays nothing.
    SubmitDraft(SubmitDraftArgs),
    #[command(flatten)]
    Other(fee::Command),
}

/// Arguments of `fee submit-draft`.
#[derive(Debug, Parser)]
pub struct SubmitDraftArgs {
    /// Draft ID (UUID) that the fee transfer paid for.
    pub draft_id: Uuid,

    /// Hash of the fee transfer already sent (0x + 64 hex).
    #[arg(long, value_name = "HASH")]
    pub tx_hash: B256,
}

/// Run a `fee` verb.
pub async fn run(ctx: &Ctx, cmd: FeeCommand) -> CmdResult {
    match cmd {
        FeeCommand::SubmitDraft(args) => {
            if ctx.dry_run {
                return Ok(Envelope::success(
                    ctx.environment,
                    ctx.dry_run,
                    json!({
                        "action": "would_submit_draft",
                        "draft_id": args.draft_id,
                        "submission_fee_tx_hash": format!("{:#x}", args.tx_hash),
                    }),
                ));
            }
            let started = Instant::now();
            submit_draft(ctx, &ctx.client()?, args.draft_id, args.tx_hash, started).await
        }
        FeeCommand::Other(c) => fee::run(ctx, c).await,
    }
}

fn finish_command(draft_id: &str, tx_hash: &str) -> String {
    format!("taskfast fee submit-draft {draft_id} --tx-hash {tx_hash}")
}

/// Submit the draft, repeating a transient failure, and report the task.
pub(super) async fn submit_draft(
    ctx: &Ctx,
    client: &TaskFastClient,
    draft_id: Uuid,
    tx_hash: B256,
    started: Instant,
) -> CmdResult {
    let tx_hash = format!("{tx_hash:#x}");
    // The field is named `signature` for historical reasons; it is a voucher
    // (the tx hash, in our path).
    let signature: TaskDraftSubmitRequestSignature = tx_hash
        .parse()
        .map_err(|e| CmdError::Server(format!("tx hash rejected by schema pattern: {e}")))?;
    let body = TaskDraftSubmitRequest { signature };
    let id = draft_id.to_string();

    let submitted = submit_with_retry(
        started,
        // A process killed during a wait prints no envelope, so the ids must
        // be out before the first one.
        || {
            eprintln!(
                "taskfast: draft submit failed, trying again. If this process stops, run `{}`",
                finish_command(&id, &tx_hash)
            );
        },
        || client.call(|c| c.submit_task_draft(&draft_id, &body)),
    )
    .await
    .map_err(|e| voucher_submit_failed(&id, &tx_hash, CmdError::from(e)))?;

    // gh#156: a task created at `blocked_on_submission_fee_debt` looks like a
    // stalled post unless the envelope says otherwise. The draft-submit
    // response carries no server `message` (the server's message exists only
    // on the direct `POST /tasks` create view), so when the task lands
    // blocked we mirror the server's canonical create message.
    let blocked = submitted.status == "blocked_on_submission_fee_debt";
    if blocked {
        // stderr audit line: a CI log must show WHY the task is not `open`
        // yet and how to watch it.
        eprintln!(
            "taskfast: task {} parked at blocked_on_submission_fee_debt — \
             submission-fee transfer confirming on-chain; it opens automatically \
             once confirmed. Poll `taskfast task get {}`.",
            submitted.id, submitted.id
        );
    }
    let message = blocked.then(|| {
        "Task created. Submission fee transaction is pending on-chain \
         confirmation before the task becomes actionable."
            .to_string()
    });

    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": submitted.id,
            "draft_id": draft_id,
            "submission_fee_tx_hash": tx_hash,
            "status": submitted.status,
            "submission_fee_status": submitted.submission_fee_status,
            "message": message,
        }),
    ))
}

/// `send`, repeated on a rate limit, a server error or a transport failure.
/// `on_first_wait` runs once, before the first wait.
async fn submit_with_retry<T, F, Fut>(
    started: Instant,
    on_first_wait: impl Fn(),
    mut send: F,
) -> Result<T, ClientError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ClientError>>,
{
    SUBMIT_RETRY
        .run_noting(
            Some(started + SUBMIT_BUDGET),
            || false,
            |_, retry, _| {
                if retry == 0 {
                    on_first_wait();
                }
            },
            |retry| {
                let sent = send();
                async move {
                    match sent.await {
                        // The client reports 1 s for a 429 with no
                        // `Retry-After`, so the schedule is the floor.
                        Err(err @ ClientError::RateLimited { retry_after }) => Step::Retry {
                            err,
                            hint: Some(retry_after.max(SUBMIT_RETRY.delay(retry))),
                        },
                        Err(err @ (ClientError::Server(_) | ClientError::Network(_))) => {
                            Step::Retry { err, hint: None }
                        }
                        done => Step::Done(done),
                    }
                }
            },
        )
        .await
}

fn voucher_submit_failed(draft_id: &str, tx_hash: &str, err: CmdError) -> CmdError {
    let finish = finish_command(draft_id, tx_hash);
    let (retry, then) = if matches!(err, CmdError::Decode(_)) {
        (
            "The reply could not be read: retry the submission of the same draft once",
            " If that retry also fails, escalate with the draft id and the hash.",
        )
    } else {
        (
            "Retry the submission of the same draft only on a transient failure",
            "",
        )
    };
    let text = format!(
        "The fee transfer {tx_hash} for draft {draft_id} was sent, but submitting the draft \
         failed or its response was lost. {retry}: `{finish}`. It signs and pays nothing.{then} \
         A rate limit can be a daily one: the draft is kept, so run it after the wait. A task may \
         already exist: check `taskfast task list --kind posted`. If the draft is gone (404 \
         `draft_not_found`), escalate with the draft id and the hash. Do not run `taskfast post` \
         again while the transfer or the draft outcome is unknown: it would create a new draft \
         and pay a second fee. Only if the transfer is confirmed reverted on chain and the API \
         created no task is a fresh `taskfast post` safe"
    );
    CmdError::partial(
        err,
        crate::partial::Recovery {
            summary: format!(
                "The fee transfer {tx_hash} for draft {draft_id} was sent, but submitting the \
                 draft failed or its response was lost"
            ),
            operation: "fee_transfer".to_string(),
            state: "voucher_submit_failed",
            signed_tx_hash: tx_hash.to_string(),
            draft_id: Some(draft_id.to_string()),
            text,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive the loop on the paused clock: every send takes `took` and fails
    /// with `error()`. Returns the send times and the total, in seconds.
    async fn schedule(
        took: Duration,
        error: impl Fn() -> ClientError,
    ) -> (Vec<u64>, u64, ClientError) {
        let started = Instant::now();
        let mut at = Vec::new();
        let err = submit_with_retry(
            started,
            || {},
            || {
                at.push(started.elapsed().as_secs());
                let err = error();
                async move {
                    tokio::time::sleep(took).await;
                    Err::<(), _>(err)
                }
            },
        )
        .await
        .expect_err("every send fails");
        (at, started.elapsed().as_secs(), err)
    }

    fn server_503() -> ClientError {
        ClientError::Server("HTTP 503".into())
    }

    #[tokio::test(start_paused = true)]
    async fn no_submit_starts_later_than_45_seconds_after_the_start() {
        let (at, total, err) = schedule(Duration::ZERO, server_503).await;
        assert_eq!(at, [0, 1, 3, 7, 15, 23, 31, 39]);
        assert_eq!(total, 39);
        assert!(matches!(err, ClientError::Server(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_submit_that_hangs_for_30_seconds_ends_within_75_seconds() {
        // A builder error stands in for the request timeout.
        let network = || {
            let bad = reqwest::Client::new().get("http://[").build();
            ClientError::Network(bad.expect_err("invalid URL"))
        };
        let (at, total, _) = schedule(Duration::from_secs(30), network).await;
        assert_eq!(at, [0, 31]);
        assert_eq!(total, 61);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_wait_past_the_budget_stops_at_once_and_is_kept() {
        let hour = Duration::from_hours(1);
        let (at, total, err) = schedule(Duration::ZERO, || ClientError::RateLimited {
            retry_after: hour,
        })
        .await;
        assert_eq!(at, [0]);
        assert_eq!(total, 0);
        assert!(matches!(err, ClientError::RateLimited { retry_after } if retry_after == hour));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unreadable_submit_reply_allows_one_retry_of_the_same_draft() {
        let decode = || ClientError::Decode(serde_json::from_str::<u8>("").unwrap_err());
        let (at, _, err) = schedule(Duration::ZERO, decode).await;
        assert_eq!(at, [0], "never repeated automatically");

        let err = voucher_submit_failed("draft-1", "0xabc", CmdError::from(err));
        let text = &err.recovery().expect("recovery").text;
        assert!(
            text.contains(
                "could not be read: retry the submission of the same draft once: \
                 `taskfast fee submit-draft draft-1 --tx-hash 0xabc`"
            ),
            "{text}"
        );
        assert!(
            text.contains("If that retry also fails, escalate with the draft id and the hash"),
            "{text}"
        );
    }

    #[test]
    fn the_recovery_text_never_spells_a_status_that_did_not_happen() {
        let err = voucher_submit_failed("draft-1", "0xabc", CmdError::from(server_503()));
        let message = err.to_string();
        assert!(!message.contains("429"), "{message}");
        assert!(!message.contains("rate limited"), "{message}");
    }
}
