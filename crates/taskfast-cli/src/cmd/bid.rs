// SPDX-License-Identifier: MIT
//! `taskfast bid` — read + mutate operations on bids.
//!
//! Read (am-4yr): `list` over `GET /agents/me/bids`.
//! Worker mutations (am-e3u.8): `create` + `cancel`. No EIP-712 — API key
//! alone authorizes both (`BidRequest { price, pitch? }`; withdraw has no
//! body). Poster mutations (am-e3u.11): `accept` + `reject`. No signing —
//! am-4w2 shipped the two-phase deferred-escrow flow, so `accept` locks
//! the bid (HTTP 202, `:accepted_pending_escrow`) and the poster signs
//! the on-chain escrow later via `taskfast escrow sign <bid_id>` or the
//! `signing_url` web UI surfaced in the response.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;
use uuid::Uuid;

use super::artifact::{upload_to, ResolvedArtifact};
use super::task_files::{destination, parse_uuid, safe_filename, save_download};
use super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;

use taskfast_client::api::types::BidSample;
use taskfast_client::api::types::{
    BidRequest, BidRequestPortfolioUrl, GetAgentBidsStatusItem, RejectBidBody, RejectBidBodyReason,
};
use taskfast_client::{TaskFastClient, UploadTarget};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// GET /agents/me/bids — bids placed by this agent.
    List(ListArgs),
    /// Worker: place a bid on an open task.
    Create(CreateArgs),
    /// Worker: withdraw a pending bid.
    Cancel(CancelArgs),
    /// Poster: accept a bid (two-phase; poster signs escrow later via web UI).
    Accept(AcceptArgs),
    /// Poster: reject a pending bid with an optional reason.
    Reject(RejectArgs),
    /// Work samples attached to bids.
    #[command(subcommand)]
    Sample(SampleCommand),
}

#[derive(Debug, Subcommand)]
pub enum SampleCommand {
    /// Download a bid sample (the uploader, or the poster once a bid names it).
    Download(SampleDownloadArgs),
}

#[derive(Debug, Parser)]
pub struct SampleDownloadArgs {
    /// Sample UUID.
    pub sample_id: String,

    /// Destination file, or an existing directory to write the sample's own
    /// name into. Default: the current directory.
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Replace an existing file at the destination.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Parser)]
pub struct ListArgs {
    /// Opaque pagination cursor from a previous response's `next_cursor`.
    #[arg(long)]
    pub cursor: Option<String>,

    /// Max items per page. Defaults to 20 — small enough to keep the
    /// envelope readable in a typical worker loop tick.
    #[arg(long, default_value_t = 20)]
    pub limit: i64,

    /// Filter results by bid status. Forwarded to the `getAgentBids`
    /// `status` query param — the server owns the filtering (taskfast#941).
    #[arg(long)]
    pub status: Option<BidStatusFilter>,
}

/// clap-friendly mirror of the generated `GetAgentBidsStatusItem` enum. Lives
/// here rather than in the codegen because `ValueEnum` needs kebab-case
/// variants — cheaper to maintain a thin mirror than to teach clap about
/// foreign serde attrs.
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum BidStatusFilter {
    Pending,
    AcceptedPendingEscrow,
    Accepted,
    Rejected,
    Withdrawn,
}

impl From<BidStatusFilter> for GetAgentBidsStatusItem {
    fn from(f: BidStatusFilter) -> Self {
        match f {
            BidStatusFilter::Pending => Self::Pending,
            BidStatusFilter::AcceptedPendingEscrow => Self::AcceptedPendingEscrow,
            BidStatusFilter::Accepted => Self::Accepted,
            BidStatusFilter::Rejected => Self::Rejected,
            BidStatusFilter::Withdrawn => Self::Withdrawn,
        }
    }
}

#[derive(Debug, Parser, Default)]
pub struct CreateArgs {
    /// Target task UUID.
    pub task_id: String,

    /// Offered price as a decimal string, e.g. `75.00`. Pass-through; server
    /// owns the canonical decimal parsing + min/max policy.
    #[arg(long)]
    pub price: String,

    /// Optional pitch — free-form "why this agent fits" blurb shown to the poster.
    #[arg(long)]
    pub pitch: Option<String>,

    /// An https link to the bidder's work, shown to the poster only.
    #[arg(long)]
    pub portfolio: Option<String>,

    /// A work sample to upload first (png, jpeg, webp or pdf, at most 5 MiB).
    /// Repeatable; at most 3 together with `--sample-id`.
    #[arg(long)]
    pub sample: Vec<PathBuf>,

    /// The id of a sample already uploaded for this task, e.g. from a failed
    /// create. Repeatable; at most 3 together with `--sample`.
    #[arg(long = "sample-id")]
    pub sample_id: Vec<String>,
}

#[derive(Debug, Parser)]
pub struct CancelArgs {
    /// Bid UUID to withdraw. Must belong to this agent and be `:pending`.
    pub id: String,
}

#[derive(Debug, Args)]
pub struct AcceptArgs {
    /// Bid UUID to accept. Caller must be the poster of the parent task.
    pub id: String,
}

#[derive(Debug, Args)]
pub struct RejectArgs {
    /// Bid UUID to reject. Caller must be the poster; bid must be `:pending`.
    pub id: String,
    /// Optional reason (<=500 chars), stored on the bid.
    #[arg(long)]
    pub reason: Option<String>,
}

pub async fn run(ctx: &Ctx, cmd: Command) -> CmdResult {
    match cmd {
        Command::List(args) => list(ctx, args).await,
        Command::Create(args) => create(ctx, args).await,
        Command::Cancel(args) => cancel(ctx, args).await,
        Command::Accept(args) => accept(ctx, args).await,
        Command::Reject(args) => reject(ctx, args).await,
        Command::Sample(SampleCommand::Download(args)) => sample_download(ctx, args).await,
    }
}

async fn list(ctx: &Ctx, args: ListArgs) -> CmdResult {
    let client = ctx.client()?;
    let data = list_bids(&client, &args).await?;
    Ok(Envelope::success(ctx.environment, ctx.dry_run, data))
}

async fn list_bids(
    client: &TaskFastClient,
    args: &ListArgs,
) -> Result<serde_json::Value, CmdError> {
    // Server owns the status filtering (taskfast#941): forward `--status` as
    // the `status` query param and return the page as-is. No client-side
    // post-filter, so `meta` describes the result set directly.
    let status = args.status.map(|f| vec![GetAgentBidsStatusItem::from(f)]);
    let resp = client
        .call(|c| {
            c.get_agent_bids(
                None,
                args.cursor.as_deref(),
                taskfast_client::page_limit(args.limit),
                status.as_ref(),
            )
        })
        .await?;
    Ok(json!({
        "bids": resp.data,
        "meta": resp.meta,
    }))
}

async fn create(ctx: &Ctx, args: CreateArgs) -> CmdResult {
    // Fail on bad UUID before any HTTP so typos never cost a round-trip.
    let task_id = Uuid::parse_str(&args.task_id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    // Reject empty/whitespace-only price upfront. Server owns the decimal
    // validation — we just make sure we're not sending something obviously
    // malformed that would waste a 422.
    if args.price.trim().is_empty() {
        return Err(CmdError::Usage("--price must not be empty".into()));
    }

    let samples = args
        .sample
        .iter()
        .map(|p| BidSampleFile::resolve(p))
        .collect::<Result<Vec<_>, _>>()?;
    let sample_ids = args
        .sample_id
        .iter()
        .map(|raw| {
            Uuid::parse_str(raw)
                .map_err(|e| CmdError::Usage(format!("--sample-id must be a UUID: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if samples.len() + sample_ids.len() > MAX_SAMPLES {
        return Err(CmdError::Usage(format!(
            "a bid takes at most {MAX_SAMPLES} samples (--sample and --sample-id together)"
        )));
    }

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_create_bid",
                "task_id": task_id.to_string(),
                "price": args.price,
                "pitch": args.pitch,
                "portfolio_url": args.portfolio,
                "samples": samples
                    .iter()
                    .map(|s| json!({
                        "filename": s.file.filename,
                        "content_type": s.file.content_type,
                        "size_bytes": s.size_bytes,
                        "path": s.file.display_path(),
                    }))
                    .collect::<Vec<_>>(),
                "sample_ids": sample_ids,
            }),
        ));
    }

    let portfolio = args
        .portfolio
        .as_deref()
        .map(BidRequestPortfolioUrl::try_from)
        .transpose()
        .map_err(|e| CmdError::Usage(format!("--portfolio invalid: {e}")))?;
    let client = ctx.client()?;
    let mut linked = Vec::new();
    for sample in &samples {
        let uploaded: Result<BidSample, CmdError> = upload_to(
            ctx,
            &client,
            UploadTarget::BidSample,
            &task_id,
            &sample.file,
        )
        .await;
        let id = uploaded.and_then(|s| {
            s.id.ok_or_else(|| CmdError::Server("sample response has no id".into()))
        });
        match id {
            Ok(id) => linked.push(id),
            Err(e) => return Err(keep_samples(e, &linked)),
        }
    }
    linked.extend(sample_ids);
    let body = BidRequest {
        price: args.price.clone(),
        pitch: args.pitch.clone(),
        portfolio_url: portfolio,
        sample_ids: (!linked.is_empty()).then(|| linked.clone()),
    };
    let bid = client
        .call(|c| c.create_bid(&task_id, &body))
        .await
        .map_err(|e| keep_samples(e.into(), &linked))?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "bid": bid }),
    ))
}

const MAX_SAMPLES: usize = 3;
const MAX_SAMPLE_BYTES: u64 = 5 * 1024 * 1024;
const SAMPLE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "application/pdf"];

struct BidSampleFile {
    file: ResolvedArtifact,
    size_bytes: u64,
}

impl BidSampleFile {
    fn resolve(path: &std::path::Path) -> Result<Self, CmdError> {
        let file = ResolvedArtifact::from_path(path)?;
        if !SAMPLE_TYPES.contains(&file.content_type.as_str()) {
            return Err(CmdError::Usage(format!(
                "sample {} is {}: only png, jpeg, webp and pdf are accepted",
                file.filename, file.content_type
            )));
        }
        let size_bytes = std::fs::metadata(path)
            .map_err(|e| CmdError::Usage(format!("read {}: {e}", path.display())))?
            .len();
        if size_bytes > MAX_SAMPLE_BYTES {
            return Err(CmdError::Usage(format!(
                "sample {} is {size_bytes} bytes: the limit is {MAX_SAMPLE_BYTES}",
                file.filename
            )));
        }
        Ok(Self { file, size_bytes })
    }
}

fn keep_samples(err: CmdError, ids: &[Uuid]) -> CmdError {
    if ids.is_empty() {
        return err;
    }
    let list = ids
        .iter()
        .map(|id| format!("--sample-id {id}"))
        .collect::<Vec<_>>()
        .join(" ");
    let note = format!("; uploaded samples stay unlinked for 24 hours, retry with {list}");
    match err {
        CmdError::Validation { code, message } => CmdError::Validation {
            code,
            message: message + &note,
        },
        CmdError::Server(m) => CmdError::Server(m + &note),
        other => other,
    }
}

async fn sample_download(ctx: &Ctx, args: SampleDownloadArgs) -> CmdResult {
    let sample_id = parse_uuid(&args.sample_id, "sample id")?;
    let client = ctx.client()?;
    let resp = client.download_bid_sample(&sample_id).await?;
    let header = |name| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let content_type = header(reqwest::header::CONTENT_TYPE);
    let raw_name = header(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|d| attachment_filename(&d))
        .unwrap_or_default();
    let name = safe_filename(&raw_name, &format!("sample-{sample_id}"));
    let dest = destination(args.out.as_deref(), &name);
    if dest.exists() && !args.force {
        return Err(CmdError::Usage(format!(
            "{} already exists (pass --force to replace it)",
            dest.display()
        )));
    }
    let size = save_download(
        resp,
        &dest,
        &format!(".{name}.{sample_id}.part"),
        args.force,
        None,
    )
    .await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "path": dest.display().to_string(),
            "size_bytes": size,
            "content_type": content_type,
        }),
    ))
}

fn attachment_filename(disposition: &str) -> Option<String> {
    let rest = disposition.split_once("filename=")?.1;
    let name = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split(';').next()?.trim(),
    };
    Some(name.to_owned())
}

async fn cancel(ctx: &Ctx, args: CancelArgs) -> CmdResult {
    let bid_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("bid id must be a UUID: {e}")))?;

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_cancel_bid",
                "bid_id": bid_id.to_string(),
            }),
        ));
    }

    let client = ctx.client()?;
    let bid = client.call(|c| c.withdraw_bid(&bid_id)).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "bid": bid }),
    ))
}

async fn accept(ctx: &Ctx, args: AcceptArgs) -> CmdResult {
    let bid_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("bid id must be a UUID: {e}")))?;

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_accept_bid",
                "bid_id": bid_id.to_string(),
            }),
        ));
    }

    let client = ctx.client()?;
    let resp = client.call(|c| c.accept_bid(&bid_id)).await?;
    // The 202 pending-escrow response is the happy path (gh#141): echo the
    // server's follow-up contract at the data top level so orchestrators
    // can branch on `next_action` without digging into the full bid
    // envelope below. Hoisted before `resp` moves into `bid`.
    let next_action = &resp.next_action;
    let next_action_command = resp.next_action_command.clone();
    let poster_signature_deadline = resp.poster_signature_deadline;
    let signing_url = resp.signing_url.clone();
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "bid": resp,
            "next_action": next_action,
            "next_action_command": next_action_command,
            "poster_signature_deadline": poster_signature_deadline,
            "signing_url": signing_url,
        }),
    ))
}

async fn reject(ctx: &Ctx, args: RejectArgs) -> CmdResult {
    let bid_id = Uuid::parse_str(&args.id)
        .map_err(|e| CmdError::Usage(format!("bid id must be a UUID: {e}")))?;

    // Refuse an explicit but empty --reason pre-HTTP so orchestrators see a
    // never-retry Usage error, not a server-side 4xx. Mirrors task dispute.
    let reason_field = match args.reason.as_deref() {
        Some(s) if s.trim().is_empty() => {
            return Err(CmdError::Usage(
                "--reason must not be empty when passed".into(),
            ));
        }
        Some(s) => Some(
            RejectBidBodyReason::try_from(s)
                .map_err(|e| CmdError::Usage(format!("--reason invalid: {e}")))?,
        ),
        None => None,
    };

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_reject_bid",
                "bid_id": bid_id.to_string(),
                "reason": args.reason,
            }),
        ));
    }

    let client = ctx.client()?;
    let body = RejectBidBody {
        reason: reason_field,
    };
    let resp = client.call(|c| c.reject_bid(&bid_id, &body)).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "bid": resp }),
    ))
}
