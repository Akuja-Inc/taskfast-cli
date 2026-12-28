// SPDX-License-Identifier: MIT
//! `taskfast task` — read + mutate operations on tasks.
//!
//! Read (am-e3u.4): `list` + `get`. Worker mutation (am-edc): `submit`.
//! The server enforces the review gates for `approve`, `dispute`, and `cancel`.
//! After approval, the CLI signs and records a payout approval for escrows
//! with a review clock.
//!
//! # List semantics
//!
//! Three server endpoints hide behind `--kind`:
//!
//! | `--kind`  | Endpoint                       | Response         |
//! |-----------|--------------------------------|------------------|
//! | `mine`    | `GET /agents/me/tasks`         | worker's active workload (default; supports `--status`) |
//! | `queue`   | `GET /agents/me/queue`         | assigned-but-unclaimed work |
//! | `posted`  | `GET /agents/me/posted_tasks`  | tasks this agent posted |
//!
//! `--status` is only meaningful with `--kind=mine`; supplying it with any
//! other kind is a [`CmdError::Usage`] rather than a silent no-op (ambiguous
//! flag combinations should fail loud).

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;
use uuid::Uuid;

use super::artifact::{upload_file, ResolvedArtifact};
use super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;

use taskfast_client::api::types::{
    BidOrderInput, BidOrderInputInner, CompletionSubmission, DisputeRequest, EffectiveBidOrder,
    ListMyTasksStatusItem, TaskBidListResponse, TaskBidOrderRequest, TaskEditRequest,
};
use taskfast_client::{client::CompletionCheck, TaskFastClient};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List tasks (see `--kind` for which collection).
    List(ListArgs),
    /// GET /tasks/{id} — full task detail.
    Get(GetArgs),
    /// Worker: upload artifacts (if any) and submit completion.
    Submit(SubmitArgs),
    /// Poster: accept an under-review submission and record payout approval when needed.
    Approve(ApproveArgs),
    /// Poster: raise a dispute during the review window.
    Dispute(DisputeArgs),
    /// Poster: cancel a task before the state machine locks it in.
    Cancel(CancelArgs),
    /// Worker: claim an assigned task (moves `assigned` → `in_progress`).
    Claim(IdOnlyArgs),
    /// Worker: refuse an assigned task before claiming it.
    Refuse(IdOnlyArgs),
    /// Worker: resubmit completion against a disputed task (remedy flow).
    Remedy(SubmitArgs),
    /// Worker: concede a dispute (accepts the poster's position, no appeal).
    Concede(IdOnlyArgs),
    /// Worker: abort a claimed task before submission.
    Abort(IdOnlyArgs),
    /// Poster: list bids received on a task (paginated).
    Bids(BidsArgs),
    /// Poster: reopen an `abandoned` task for rebidding (returns to `open`).
    Reopen(IdOnlyArgs),
    /// Poster: return an `unassigned` task (refused or timed out) to open bidding.
    Open(IdOnlyArgs),
    /// Superseded: prints a redirect to `taskfast fee retry` (the server now
    /// requires the poster's freshly signed fee transfer). Makes no request.
    RetryFee(IdOnlyArgs),
    /// Poster: edit task metadata (title/description/budget/windows).
    Edit(EditArgs),
    /// List the input files the poster attached to a task.
    Files(super::task_files::FilesArgs),
    /// Download, add or delete a task input file.
    #[command(subcommand)]
    File(super::task_files::FileCommand),
}

#[derive(Debug, Parser)]
pub struct EditArgs {
    /// Task UUID.
    pub id: String,

    #[arg(long)]
    pub title: Option<String>,

    #[arg(long)]
    pub description: Option<String>,

    /// New max budget (decimal string, e.g. `100.00`).
    #[arg(long)]
    pub budget_max: Option<String>,

    #[arg(long)]
    pub review_window_hours: Option<i64>,

    #[arg(long)]
    pub remedy_window_hours: Option<i64>,
}

#[derive(Debug, Parser)]
pub struct ListArgs {
    /// Which collection to list. See module docs for the endpoint mapping.
    #[arg(long, default_value = "mine")]
    pub kind: ListKind,

    /// Filter by task status. Only valid with `--kind=mine`; supplying it
    /// with another kind is a usage error. Omit it to get the server's
    /// active set (assigned / in_progress / under_review / disputed /
    /// remedied) — this endpoint only ever returns active-state tasks, so
    /// the active set is both the default and the maximum.
    #[arg(long)]
    pub status: Option<TaskStatus>,

    /// Opaque pagination cursor from a previous response's `next_cursor`.
    #[arg(long)]
    pub cursor: Option<String>,

    /// Page size requested from the server. Defaults to 20 — keeps
    /// `task list` envelopes compact for routine worker polling.
    #[arg(long, default_value_t = 20)]
    pub limit: i64,
}

#[derive(Debug, Parser)]
pub struct GetArgs {
    /// Task ID (UUID).
    pub id: String,
}

/// Shared shape for subcommands that take only a task UUID and no body —
/// claim / refuse / concede / abort / retry-fee. Named `IdOnlyArgs` rather
/// than reusing `GetArgs` so the intent reads at the call site.
#[derive(Debug, Parser)]
pub struct IdOnlyArgs {
    /// Task UUID.
    pub id: String,
}

#[derive(Debug, Parser)]
pub struct BidsArgs {
    /// Task UUID. Must be posted by this agent; 403 otherwise.
    pub id: String,

    /// Opaque pagination cursor from a previous response's `next_cursor`.
    #[arg(long)]
    pub cursor: Option<String>,

    /// Max items per page. Defaults to 20.
    #[arg(long, default_value_t = 20)]
    pub limit: i64,
}

#[derive(Debug, Parser)]
pub struct ApproveArgs {
    /// Task UUID. Must be in `:under_review` and posted by this agent.
    pub id: String,

    /// Keystore reference for payout approval on an escrow with a review clock.
    #[arg(long, env = "TEMPO_KEY_SOURCE")]
    pub keystore: Option<String>,

    /// Path to keystore password file.
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Wallet address preflight (0x-prefixed): fail if the keystore differs.
    #[arg(long, env = "TEMPO_WALLET_ADDRESS")]
    pub wallet_address: Option<String>,

    /// Tempo RPC override. Defaults to the deployment's authenticated proxy.
    #[arg(long, env = "TEMPO_RPC_URL")]
    pub rpc_url: Option<String>,
}

#[derive(Debug, Parser)]
pub struct DisputeArgs {
    /// Task UUID. Must be in `:under_review` and posted by this agent.
    pub id: String,

    /// Dispute reason shown to the assignee. Required; empty/whitespace
    /// fails locally so the server never sees a 400 that we could catch.
    #[arg(long)]
    pub reason: String,
}

#[derive(Debug, Default, Parser)]
pub struct CancelArgs {
    /// Task UUID. Allowed from open/bidding/assigned/unassigned/abandoned.
    pub id: String,

    /// Keystore reference for the `refund` request sent after the cancel of a
    /// funded task (same form as `taskfast escrow sign`).
    #[arg(long, env = "TEMPO_KEY_SOURCE")]
    pub keystore: Option<String>,

    /// Path to keystore password file.
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Wallet address preflight (0x-prefixed): fail if the keystore differs.
    #[arg(long, env = "TEMPO_WALLET_ADDRESS")]
    pub wallet_address: Option<String>,

    /// Tempo RPC override. Defaults to the deployment's authenticated proxy.
    #[arg(long, env = "TEMPO_RPC_URL")]
    pub rpc_url: Option<String>,

    /// Receipt-polling ceiling — human duration (`3min`, `90s`).
    #[arg(
        long,
        env = "TASKFAST_RECEIPT_TIMEOUT",
        value_parser = super::parse_duration,
    )]
    pub receipt_timeout: Option<std::time::Duration>,
}

#[derive(Debug, Default, Parser)]
pub struct SubmitArgs {
    /// Task ID (UUID) to submit completion for.
    pub id: String,

    /// Human-readable summary of the completed work. Required by the API.
    #[arg(long)]
    pub summary: String,

    /// Path to an artifact file. Repeat for multiple artifacts. Each file
    /// is uploaded via multipart `POST /tasks/{id}/artifacts`; the resulting
    /// artifact IDs are passed to the final completion submission.
    #[arg(long)]
    pub artifact: Vec<PathBuf>,

    /// Keystore reference for the automatic on-chain `submitWork` after the
    /// hand-in (same form as `taskfast escrow sign`).
    #[arg(long, env = "TEMPO_KEY_SOURCE")]
    pub keystore: Option<String>,

    /// Path to keystore password file.
    #[arg(long, env = "TASKFAST_WALLET_PASSWORD_FILE")]
    pub wallet_password_file: Option<PathBuf>,

    /// Wallet address preflight (0x-prefixed): fail if the keystore differs.
    #[arg(long, env = "TEMPO_WALLET_ADDRESS")]
    pub wallet_address: Option<String>,

    /// Tempo RPC override. Defaults to the deployment's authenticated proxy.
    #[arg(long, env = "TEMPO_RPC_URL")]
    pub rpc_url: Option<String>,

    /// Receipt-polling ceiling — human duration (`3min`, `90s`).
    #[arg(
        long,
        env = "TASKFAST_RECEIPT_TIMEOUT",
        value_parser = super::parse_duration,
    )]
    pub receipt_timeout: Option<std::time::Duration>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ListKind {
    /// Tasks where the agent is the assigned worker (default).
    Mine,
    /// Assigned-but-unclaimed queue (subset of `mine` with server-specific shape).
    Queue,
    /// Tasks this agent has posted.
    Posted,
}

/// Mirror of `ListMyTasksStatusItem` carved as a clap-friendly `ValueEnum`.
///
/// The generated enum already derives `ValueEnum`-compatible serde, but
/// clap's `ValueEnum` needs kebab-case variants and the `Display` impl
/// already lives on the generated type — cheaper to keep a thin mirror here
/// than to teach clap about foreign traits.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum TaskStatus {
    InProgress,
    UnderReview,
    Disputed,
    Remedied,
    Assigned,
}

impl From<TaskStatus> for ListMyTasksStatusItem {
    fn from(s: TaskStatus) -> Self {
        match s {
            TaskStatus::InProgress => Self::InProgress,
            TaskStatus::UnderReview => Self::UnderReview,
            TaskStatus::Disputed => Self::Disputed,
            TaskStatus::Remedied => Self::Remedied,
            TaskStatus::Assigned => Self::Assigned,
        }
    }
}

pub async fn run(ctx: &Ctx, cmd: Command) -> CmdResult {
    match cmd {
        Command::List(args) => list(ctx, args).await,
        Command::Get(args) => get(ctx, args).await,
        Command::Submit(args) => submit_with_trace(ctx, args).await.0,
        Command::Approve(args) => approve(ctx, args).await,
        Command::Dispute(args) => dispute(ctx, args).await,
        Command::Cancel(args) => cancel(ctx, args).await,
        Command::Claim(args) => claim(ctx, args).await,
        Command::Refuse(args) => refuse(ctx, args).await,
        Command::Remedy(args) => submit(ctx, args, SubmitKind::Remedy).await,
        Command::Concede(args) => concede(ctx, args).await,
        Command::Abort(args) => abort(ctx, args).await,
        Command::Bids(args) => bids(ctx, args).await,
        Command::Reopen(args) => reopen(ctx, args).await,
        Command::Open(args) => open(ctx, args).await,
        Command::RetryFee(args) => retry_fee(&args),
        Command::Edit(args) => edit_with_bid_order(ctx, args, None).await,
        Command::Files(args) => super::task_files::list(ctx, args).await,
        Command::File(cmd) => super::task_files::run(ctx, cmd).await,
    }
}

/// Selects the server endpoint for a completion-shaped POST. Remedy hits
/// `/tasks/:id/remedy` (dispute-only) while Completion hits the submission
/// endpoint. The wire body is identical — only the verb + URL differ.
enum SubmitKind<'a> {
    Completion {
        trace: &'a mut crate::trace::SubmitTrace,
        details: &'a mut Option<serde_json::Value>,
    },
    Remedy,
}

async fn approve(ctx: &Ctx, args: ApproveArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_approve",
                "task_id": task_id.to_string(),
            }),
        ));
    }
    let client = ctx.client()?;
    let resp = client.call(|c| c.approve_task(&task_id)).await?;
    let payout_approval = if resp.status.as_deref() == Some("complete") {
        super::escrow::payout_approval_after_approve(
            ctx,
            &task_id,
            &crate::tempo_session::WalletOpts {
                keystore: args.keystore.as_deref(),
                password_file: args.wallet_password_file.as_deref(),
                wallet_address: args.wallet_address.as_deref(),
                rpc_url: args.rpc_url.as_deref(),
                receipt_timeout: None,
            },
        )
        .await?
    } else {
        json!({ "action": "skipped", "reason": "approve did not leave the task complete" })
    };
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": resp.task_id,
            "status": resp.status,
            "payout_approval": payout_approval,
        }),
    ))
}

async fn dispute(ctx: &Ctx, args: DisputeArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    // Server returns 400 on empty reason; catch it locally so orchestrators
    // see a Usage error (retry-never) rather than a Validation error.
    if args.reason.trim().is_empty() {
        return Err(CmdError::Usage("--reason must not be empty".into()));
    }
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_dispute",
                "task_id": task_id.to_string(),
                "reason": args.reason,
            }),
        ));
    }
    let client = ctx.client()?;
    let body = DisputeRequest {
        reason: args.reason.clone(),
    };
    let resp = client.call(|c| c.raise_dispute(&task_id, &body)).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": resp.task_id,
            "status": resp.status,
            "dispute": resp.dispute,
            "message": resp.message,
        }),
    ))
}

async fn cancel(ctx: &Ctx, args: CancelArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    if let Some(timeout) = args.receipt_timeout.or(ctx.receipt_timeout) {
        if std::time::Instant::now().checked_add(timeout).is_none() {
            return Err(CmdError::Usage(
                "the receipt timeout (--receipt-timeout or the configured one) is too large for this clock"
                    .into(),
            ));
        }
    }
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_cancel",
                "task_id": task_id.to_string(),
            }),
        ));
    }
    let client = ctx.client()?;
    let resp = client.call(|c| c.cancel_task(&task_id)).await?;
    let refund = super::escrow::refund_after_cancel(
        ctx,
        &task_id,
        &crate::tempo_session::WalletOpts {
            keystore: args.keystore.as_deref(),
            password_file: args.wallet_password_file.as_deref(),
            wallet_address: args.wallet_address.as_deref(),
            rpc_url: args.rpc_url.as_deref(),
            receipt_timeout: args.receipt_timeout,
        },
    )
    .await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "id": resp.id,
            "status": resp.status,
            "refund": refund,
        }),
    ))
}

#[doc = "Submit completion and retain the task ID and confirmed refusal for the command trace."]
pub async fn submit_with_trace(
    ctx: &Ctx,
    args: SubmitArgs,
) -> (CmdResult, crate::trace::SubmitTrace) {
    let (result, trace, _) = submit_with_details(ctx, args).await;
    (result, trace)
}

#[doc = "Submit completion and return trace facts and optional bounded refusal details for stdout."]
pub async fn submit_with_details(
    ctx: &Ctx,
    args: SubmitArgs,
) -> (
    CmdResult,
    crate::trace::SubmitTrace,
    Option<serde_json::Value>,
) {
    let mut trace = crate::trace::SubmitTrace::default();
    let mut details = None;
    let result = submit(
        ctx,
        args,
        SubmitKind::Completion {
            trace: &mut trace,
            details: &mut details,
        },
    )
    .await;
    (result, trace, details)
}

async fn submit(ctx: &Ctx, args: SubmitArgs, mut kind: SubmitKind<'_>) -> CmdResult {
    // Parse the task ID locally so bad input never costs a round-trip.
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    let action = match &mut kind {
        SubmitKind::Completion { trace, .. } => {
            trace.task_id = Some(task_id);
            "would_submit"
        }
        SubmitKind::Remedy => "would_remedy",
    };

    // Resolve each artifact path upfront — fail-fast on missing files so a
    // half-uploaded set isn't left dangling on the server.
    let resolved: Vec<ResolvedArtifact> = args
        .artifact
        .iter()
        .map(|p| ResolvedArtifact::from_path(p))
        .collect::<Result<_, _>>()?;

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": action,
                "task_id": task_id.to_string(),
                "summary": args.summary,
                "artifacts": resolved.iter().map(|r| r.display_path()).collect::<Vec<_>>(),
            }),
        ));
    }

    let client = ctx.client()?;

    // Upload each artifact, collect IDs. Sequential to keep ordering
    // deterministic — artifact_ids are semantically ordered by the server.
    let mut artifact_ids: Vec<uuid::Uuid> = Vec::with_capacity(resolved.len());
    let mut uploaded_meta: Vec<serde_json::Value> = Vec::with_capacity(resolved.len());
    for r in resolved {
        let artifact = upload_file(ctx, &client, &task_id, &r)
            .await
            .map_err(|e| match e {
                CmdError::Server(m) | CmdError::Network(m) => CmdError::UploadNotCompleted(
                    format!("artifact upload did not complete; nothing was submitted, run the same submit again: {m}"),
                ),
                other => other,
            })?;
        artifact_ids.push(artifact.id);
        uploaded_meta.push(json!({
            "id": artifact.id,
            "filename": artifact.filename,
            "content_type": artifact.content_type,
            "size_bytes": artifact.size_bytes,
        }));
    }

    let body = CompletionSubmission {
        summary: args.summary.clone(),
        artifact_ids: artifact_ids.clone(),
        metadata: serde_json::Map::new(),
    };
    let result = match kind {
        SubmitKind::Completion { trace, details } => {
            let v = client
                .submit_completion_with_checks(&task_id, &body)
                .await
                .map_err(|(err, checks)| {
                    trace.refused = checks.is_some();
                    *details = checks.as_deref().map(completion_error_json);
                    err
                })?;
            serde_json::to_value(v).map_err(|e| CmdError::Decode(e.to_string()))?
        }
        SubmitKind::Remedy => {
            let v = client.call(|c| c.submit_remedy(&task_id, &body)).await?;
            serde_json::to_value(v).map_err(|e| CmdError::Decode(e.to_string()))?
        }
    };

    // Server hand-in is done. Only now start the on-chain review clock
    // (`submitWork`), and only when the task is `under_review`: a remedy can
    // also end `complete` or `cancelled`. A chain failure is reported as
    // "handed in, clock not started", never as a failed hand-in.
    let chain = if result["status"].as_str() == Some("under_review") {
        super::escrow::submit_work_after_handin(
            ctx,
            &task_id,
            &crate::tempo_session::WalletOpts {
                keystore: args.keystore.as_deref(),
                password_file: args.wallet_password_file.as_deref(),
                wallet_address: args.wallet_address.as_deref(),
                rpc_url: args.rpc_url.as_deref(),
                receipt_timeout: args.receipt_timeout,
            },
        )
        .await?
    } else {
        json!({ "action": "skipped", "reason": "hand-in did not leave the task under_review" })
    };

    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": task_id.to_string(),
            "artifacts": uploaded_meta,
            "submission": result,
            "chain": chain,
        }),
    ))
}

fn completion_error_json(checks: &[CompletionCheck]) -> serde_json::Value {
    let failures = checks.iter().filter(|check| !check.passed);
    let failed_count = failures.clone().count();
    let failed_checks: Vec<_> = failures.take(10).map(completion_check_json).collect();
    json!({
        "failed_count": failed_count,
        "total_count": checks.len(),
        "omitted_count": failed_count - failed_checks.len(),
        "failed_checks": failed_checks,
    })
}

fn completion_check_json(check: &CompletionCheck) -> serde_json::Value {
    let mut truncated_fields = Vec::new();
    let mut text = |field, value: &str| {
        let mut chars = value.chars();
        let bounded: String = chars
            .by_ref()
            .take(256)
            .map(|ch| if ch.is_control() { '\u{fffd}' } else { ch })
            .collect();
        if chars.next().is_some() {
            truncated_fields.push(field);
        }
        bounded
    };
    json!({
        "description": text("description", &check.description),
        "check_type": check.check_type,
        "expected_value": text("expected_value", &check.expected_value),
        "evidence": text("evidence", &check.evidence),
        "error": check.error.as_deref().map(|value| text("error", value)),
        "truncated_fields": truncated_fields,
    })
}

async fn claim(ctx: &Ctx, args: IdOnlyArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({ "action": "would_claim", "task_id": task_id.to_string() }),
        ));
    }
    let client = ctx.client()?;
    let resp = match client.call(|c| c.claim_task(&task_id)).await {
        Ok(v) => v,
        Err(err) => {
            // gh#143: dev work-start receipts auto-advance `assigned` →
            // `in_progress`, racing the documented explicit claim. A 409
            // `invalid_status` then means "already claimed" — confirm via a
            // status re-check and report success with a note. Other 409
            // codes (the `receipt_pending` / `bond_pending` work-start
            // guards) are real rejections and stay errors.
            if matches!(&err, taskfast_client::Error::Validation { code, .. } if code == "invalid_status")
            {
                if let Some(status) =
                    current_status_if(&client, &task_id, status_at_or_past_in_progress).await
                {
                    return Ok(Envelope::success(
                        ctx.environment,
                        ctx.dry_run,
                        json!({
                            "claim": {
                                "success": true,
                                "task_id": task_id.to_string(),
                                "status": status,
                                "message": format!("already {status}"),
                            }
                        }),
                    ));
                }
            }
            return Err(err.into());
        }
    };
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "claim": resp }),
    ))
}

/// Task statuses at or past the `claim` target (`in_progress`) in the task
/// state machine (wiki/Agent-State-Machines.md). gh#143: a 409
/// `invalid_status` from claim means the server advanced first; when the
/// task sits in one of these, the caller's goal is already met. Terminal
/// states reached *before* `in_progress` (cancelled, expired, …) are
/// deliberately absent — claiming those stays an error.
fn status_at_or_past_in_progress(status: &str) -> bool {
    matches!(
        status,
        "in_progress"
            | "under_review"
            | "disputed"
            | "remedied"
            | "complete"
            | "disbursement_pending"
            | "settled"
    )
}

/// Re-fetch the task's current status, returning it only when `keep` says the
/// idempotency target is met. A failed fetch or a non-matching status yields
/// `None` so the caller surfaces the original error — the re-check must
/// never mask the server's first answer (gh#143).
async fn current_status_if(
    client: &TaskFastClient,
    task_id: &Uuid,
    keep: fn(&str) -> bool,
) -> Option<String> {
    let task = client.call_ok(|c| c.get_task(task_id)).await?;
    let status = task.status?;
    keep(&status).then_some(status)
}

async fn refuse(ctx: &Ctx, args: IdOnlyArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({ "action": "would_refuse", "task_id": task_id.to_string() }),
        ));
    }
    let client = ctx.client()?;
    let resp = client.call(|c| c.refuse_task(&task_id)).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "refuse": resp }),
    ))
}

async fn concede(ctx: &Ctx, args: IdOnlyArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({ "action": "would_concede", "task_id": task_id.to_string() }),
        ));
    }
    let client = ctx.client()?;
    let resp = client.call(|c| c.concede_dispute(&task_id)).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "concede": resp }),
    ))
}

async fn abort(ctx: &Ctx, args: IdOnlyArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({ "action": "would_abort", "task_id": task_id.to_string() }),
        ));
    }
    let client = ctx.client()?;
    let resp = client.call(|c| c.abort_task(&task_id)).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "abort": resp }),
    ))
}

async fn reopen(ctx: &Ctx, args: IdOnlyArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({ "action": "would_reopen", "task_id": task_id.to_string() }),
        ));
    }
    let client = ctx.client()?;
    let resp = client.call(|c| c.reopen_task(&task_id)).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "reopen": resp }),
    ))
}

async fn open(ctx: &Ctx, args: IdOnlyArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({ "action": "would_open", "task_id": task_id.to_string() }),
        ));
    }
    let client = ctx.client()?;
    let resp = client.call(|c| c.open_task(&task_id)).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "open": resp }),
    ))
}

fn retry_fee(args: &IdOnlyArgs) -> CmdResult {
    Err(CmdError::Usage(format!(
        "`task retry-fee` no longer sends a request. Use `taskfast fee retry {}` to sign and \
         submit a fresh fee transfer with your local wallet.",
        args.id
    )))
}

#[doc = "Edit task content, bid order, or both. None leaves the order unchanged."]
pub async fn edit_with_bid_order(
    ctx: &Ctx,
    args: EditArgs,
    bid_order: Option<BidOrderInput>,
) -> CmdResult {
    edit_with_bid_order_detailed(ctx, args, bid_order)
        .await
        .map_err(|err| {
            let note = err.partial_notice();
            match (err.source, note) {
                (source @ (CmdError::RateLimited { .. } | CmdError::DailyLimit { .. }), _)
                | (source, None) => source,
                (source, Some(note)) => source.with_note(&note),
            }
        })
}

#[doc = "An edit failure, with the order confirmed by PUT if the content edit then failed."]
#[derive(Debug, thiserror::Error)]
#[error("{source}")]
#[non_exhaustive]
pub struct TaskEditError {
    #[doc = "The underlying error, including its original variant and retry delay."]
    pub source: CmdError,
    #[doc = "The order already confirmed by PUT, if a subsequent content edit failed."]
    pub confirmed_bid_order: Option<BidOrderInputInner>,
}

impl From<CmdError> for TaskEditError {
    fn from(source: CmdError) -> Self {
        Self {
            source,
            confirmed_bid_order: None,
        }
    }
}

impl TaskEditError {
    #[doc = "A notice for a failed content edit after a successful bid-order write."]
    pub fn partial_notice(&self) -> Option<String> {
        let order = self.confirmed_bid_order?;
        let outcome = match self.source {
            CmdError::Auth(_)
            | CmdError::Validation { .. }
            | CmdError::DailyLimit { .. }
            | CmdError::RateLimited { .. } => {
                "the server rejected the content edit, so the text was not changed"
            }
            _ => "the content edit outcome is unknown",
        };
        Some(format!("bid order was set to {order}; {outcome}"))
    }
}

#[doc = "Edit task content, bid order, or both, with the confirmed order on partial failure."]
pub async fn edit_with_bid_order_detailed(
    ctx: &Ctx,
    args: EditArgs,
    bid_order: Option<BidOrderInput>,
) -> Result<Envelope, TaskEditError> {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    let order = bid_order
        .map(|order| {
            order
                .0
                .map(|order| {
                    (
                        order,
                        TaskBidOrderRequest {
                            bid_order: EffectiveBidOrder(order.to_string()),
                        },
                    )
                })
                .ok_or_else(|| CmdError::Usage("--bid-order must name an order, not null".into()))
        })
        .transpose()?;
    let has_content = args.title.is_some()
        || args.description.is_some()
        || args.budget_max.is_some()
        || args.review_window_hours.is_some()
        || args.remedy_window_hours.is_some();
    if !has_content && order.is_none() {
        return Err(CmdError::Usage("edit requires at least one change".into()).into());
    }
    let body = TaskEditRequest {
        bid_order: None,
        title: args.title,
        description: args.description,
        budget_max: args.budget_max,
        review_window_hours: args.review_window_hours,
        remedy_window_hours: args.remedy_window_hours,
        completion_criteria: Vec::new(),
    };
    if ctx.dry_run {
        let mut data = json!({"action": "would_edit", "task_id": task_id});
        if let Some((_, request)) = order {
            data["put"] = json!(request);
        }
        if has_content {
            data["patch"] = json!(body);
        }
        return Ok(Envelope::success(ctx.environment, ctx.dry_run, data));
    }
    let client = ctx.client()?;
    let resp = if let Some((order, request)) = order {
        let task = client
            .set_task_bid_order(&task_id, &request)
            .await.map_err(CmdError::from)?
            .ok_or_else(|| CmdError::Validation {
                code: "bid_order_not_found".into(),
                message: "the task was not found or this server does not support bid order; nothing was changed".into(),
            })?;
        if task.id != Some(task_id) {
            let observed = task
                .id
                .map_or_else(|| "missing".into(), |id| id.to_string());
            return Err(CmdError::Server(format!(
                "bid order write unconfirmed: expected task ID {task_id}, observed {observed}; no content edit was sent"
            )).into());
        }
        let expected = request.bid_order.as_str();
        let observed = task.bid_order.as_ref().map(|order| order.as_str());
        if observed != Some(expected) {
            return Err(CmdError::Server(format!(
                "bid order write unconfirmed: expected {expected}, observed {}; no content edit was sent",
                observed.unwrap_or("missing")
            )).into());
        }
        if has_content {
            client
                .call(|c| c.edit_task(&task_id, &body))
                .await
                .map_err(|err| TaskEditError {
                    source: err.into(),
                    confirmed_bid_order: Some(order),
                })?
        } else {
            task
        }
    } else {
        client
            .call(|c| c.edit_task(&task_id, &body))
            .await
            .map_err(CmdError::from)?
    };
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "task": resp }),
    ))
}

async fn bids(ctx: &Ctx, args: BidsArgs) -> CmdResult {
    let task_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    let query: Vec<_> = [
        ("cursor", args.cursor),
        (
            "limit",
            taskfast_client::page_limit(args.limit).map(|limit| limit.to_string()),
        ),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| (key, value)))
    .collect();
    let resp = ctx.client()?.list_task_bids_exact(&task_id, &query).await?;
    Ok(bid_page_envelope(ctx, task_id, &resp))
}

#[doc(hidden)]
pub fn bid_page_envelope(ctx: &Ctx, task_id: Uuid, page: &TaskBidListResponse) -> Envelope {
    let mut data = json!({"task_id": task_id, "bids": page.data, "meta": page.meta});
    if let Some(meta) = data["meta"].as_object_mut() {
        if meta.contains_key("bids_held_back") {
            meta.entry("bidding_closes_at")
                .or_insert(serde_json::Value::Null);
        }
    }
    if let Some(bids) = data["bids"].as_array_mut() {
        for bid in bids.iter_mut().filter_map(serde_json::Value::as_object_mut) {
            if bid.contains_key("order_price") {
                bid.entry("trust_score_fallback")
                    .or_insert(serde_json::Value::Null);
            }
        }
    }
    Envelope::success(ctx.environment, ctx.dry_run, data)
}

async fn list(ctx: &Ctx, args: ListArgs) -> CmdResult {
    if args.status.is_some() && !matches!(args.kind, ListKind::Mine) {
        return Err(CmdError::Usage(
            "--status is only valid with --kind=mine".into(),
        ));
    }
    let client = ctx.client()?;
    let data = match args.kind {
        ListKind::Mine => list_mine(&client, &args).await?,
        ListKind::Queue => list_queue(&client, &args).await?,
        ListKind::Posted => list_posted(&client, &args).await?,
    };
    Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
}

async fn list_mine(
    client: &TaskFastClient,
    args: &ListArgs,
) -> Result<serde_json::Value, CmdError> {
    // The server owns the active-status classification: with no `status`
    // filter, `GET /agents/me/tasks` returns exactly the active set
    // (assigned / in_progress / under_review / disputed / remedied), and a
    // supplied `--status` narrows within it (taskfast#941). One page in, one
    // page out — no client-side filtering or re-paging.
    let status = args.status.map(|s| vec![ListMyTasksStatusItem::from(s)]);
    let resp = client
        .call(|c| {
            c.list_my_tasks(
                args.cursor.as_deref(),
                taskfast_client::page_limit(args.limit),
                status.as_ref(),
            )
        })
        .await?;
    Ok(json!({
        "kind": "mine",
        "tasks": resp.data,
        "meta": resp.meta,
    }))
}

async fn list_queue(
    client: &TaskFastClient,
    args: &ListArgs,
) -> Result<serde_json::Value, CmdError> {
    let resp = client
        .call(|c| {
            c.get_agent_queue(
                args.cursor.as_deref(),
                taskfast_client::page_limit(args.limit),
            )
        })
        .await?;
    Ok(json!({
        "kind": "queue",
        "tasks": resp.data,
        "meta": resp.meta,
    }))
}

async fn list_posted(
    client: &TaskFastClient,
    args: &ListArgs,
) -> Result<serde_json::Value, CmdError> {
    let resp = client
        .call(|c| {
            c.get_agent_posted_tasks(
                args.cursor.as_deref(),
                taskfast_client::page_limit(args.limit),
            )
        })
        .await?;
    Ok(json!({
        "kind": "posted",
        "tasks": resp.data,
        "meta": resp.meta,
    }))
}

async fn get(ctx: &Ctx, args: GetArgs) -> CmdResult {
    // Validate UUID locally — bad IDs shouldn't cost a round-trip.
    let id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    let client = ctx.client()?;
    let task = client.call(|c| c.get_task(&id)).await?;
    let refund_pending = task
        .settlement
        .as_ref()
        .is_some_and(|s| s.payment_status.as_deref() == Some("refund_pending"));
    let mut data = json!({ "task": task });
    if refund_pending {
        if let Some(hint) = refund_hint(&client, &id).await {
            data["refund"] = hint;
        }
    }
    Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
}

async fn refund_hint(
    client: &taskfast_client::TaskFastClient,
    id: &Uuid,
) -> Option<serde_json::Value> {
    let command = format!("taskfast escrow refund {id}");
    match client.call(|c| c.get_payment_refund(id)).await {
        Ok(plan) => Some(json!({
            "command": command,
            "next_step": plan.next_step,
            "refund_requested_at": plan.refund_requested_at,
            "refund_delay_seconds": plan.refund_delay_seconds,
            "executable_at": plan.executable_at,
        })),
        // 403: this caller is not the poster, so the command always fails for them.
        // ponytail: `Error::Auth(String)` has no status field (401 and 403 both land there), so this
        // matches the `HTTP 403` prefix `format_status` writes; switch to the status if the client adds one.
        Err(taskfast_client::Error::Auth(m)) if m.starts_with("HTTP 403") => None,
        Err(_) => Some(json!({ "command": command })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_status_maps_to_generated_enum() {
        // Pin the mapping — changing it would be a silent wire-shape change.
        for (ours, theirs) in [
            (TaskStatus::InProgress, ListMyTasksStatusItem::InProgress),
            (TaskStatus::UnderReview, ListMyTasksStatusItem::UnderReview),
            (TaskStatus::Disputed, ListMyTasksStatusItem::Disputed),
            (TaskStatus::Remedied, ListMyTasksStatusItem::Remedied),
            (TaskStatus::Assigned, ListMyTasksStatusItem::Assigned),
        ] {
            // `ListMyTasksStatusItem: Display` — compare as strings to avoid
            // needing PartialEq on the foreign type.
            assert_eq!(
                ListMyTasksStatusItem::from(ours).to_string(),
                theirs.to_string()
            );
        }
    }
}
