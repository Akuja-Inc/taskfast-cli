// SPDX-License-Identifier: MIT
//! `taskfast bid` with work samples (gh#3120): `create` with `--portfolio`,
//! `--sample` and `--sample-id`, and `sample download`. The 1.0 types in
//! [`super::bid`] stay as they were; this entry point wraps them.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use serde_json::json;
use uuid::Uuid;

use super::artifact::{upload_to, ResolvedArtifact};
use super::bid::{AcceptArgs, CancelArgs, Command, CreateArgs, ListArgs, RejectArgs};
use super::task_files::{destination, parse_uuid, safe_filename, save_download};
use super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;

use taskfast_client::api::types::{BidRequest, BidRequestPortfolioUrl, BidSample};
use taskfast_client::UploadTarget;

#[derive(Debug, Subcommand)]
pub enum BidCommand {
    /// GET /agents/me/bids — bids placed by this agent.
    List(ListArgs),
    /// Worker: place a bid on an open task, optionally with a portfolio link and samples.
    Create(CreateWithSamplesArgs),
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

#[derive(Debug, Parser)]
pub struct CreateWithSamplesArgs {
    #[command(flatten)]
    pub base: CreateArgs,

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

pub async fn run(ctx: &Ctx, cmd: BidCommand) -> CmdResult {
    match cmd {
        BidCommand::List(a) => super::bid::run(ctx, Command::List(a)).await,
        BidCommand::Cancel(a) => super::bid::run(ctx, Command::Cancel(a)).await,
        BidCommand::Accept(a) => super::bid::run(ctx, Command::Accept(a)).await,
        BidCommand::Reject(a) => super::bid::run(ctx, Command::Reject(a)).await,
        BidCommand::Create(a) => create(ctx, a).await,
        BidCommand::Sample(SampleCommand::Download(a)) => sample_download(ctx, a).await,
    }
}

async fn create(ctx: &Ctx, full: CreateWithSamplesArgs) -> CmdResult {
    let CreateWithSamplesArgs {
        base: args,
        portfolio,
        sample,
        sample_id,
    } = full;
    // Fail on bad UUID before any HTTP so typos never cost a round-trip.
    let task_id = Uuid::parse_str(&args.task_id)
        .map_err(|e| CmdError::Usage(format!("task id must be a UUID: {e}")))?;
    // Reject empty/whitespace-only price upfront. Server owns the decimal
    // validation — we just make sure we're not sending something obviously
    // malformed that would waste a 422.
    if args.price.trim().is_empty() {
        return Err(CmdError::Usage("--price must not be empty".into()));
    }

    let portfolio = portfolio
        .as_deref()
        .map(BidRequestPortfolioUrl::try_from)
        .transpose()
        .map_err(|e| CmdError::Usage(format!("--portfolio invalid: {e}")))?;
    if portfolio
        .as_ref()
        .is_some_and(|u| !u.to_string().to_ascii_lowercase().starts_with("https://"))
    {
        return Err(CmdError::Usage(
            "--portfolio must be an https:// link".into(),
        ));
    }
    let samples = sample
        .iter()
        .map(|p| BidSampleFile::resolve(p))
        .collect::<Result<Vec<_>, _>>()?;
    let sample_ids = sample_id
        .iter()
        .map(|raw| {
            Uuid::parse_str(raw)
                .map_err(|e| CmdError::Usage(format!("--sample-id must be a UUID: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut distinct = sample_ids.clone();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() != sample_ids.len() {
        return Err(CmdError::Usage(
            "--sample-id must not repeat the same id".into(),
        ));
    }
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
                "portfolio_url": portfolio,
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

    let client = ctx.client()?;
    let mut uploaded_ids = Vec::new();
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
            Ok(id) => uploaded_ids.push(id),
            Err(e) => return Err(keep_samples(e, &uploaded_ids, false)),
        }
    }
    let linked: Vec<Uuid> = uploaded_ids.iter().copied().chain(sample_ids).collect();
    let body = BidRequest {
        price: args.price.clone(),
        pitch: args.pitch.clone(),
        portfolio_url: portfolio,
        sample_ids: (!linked.is_empty()).then(|| linked.clone()),
    };
    let bid = client
        .call(|c| c.create_bid(&task_id, &body))
        .await
        .map_err(|e| keep_samples(e.into(), &uploaded_ids, true))?;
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
        let meta = std::fs::metadata(path)
            .map_err(|e| CmdError::Usage(format!("read {}: {e}", path.display())))?;
        let size_bytes = meta.len();
        if !meta.is_file() || size_bytes == 0 {
            return Err(CmdError::Usage(format!(
                "sample {} must be a non-empty file",
                file.filename
            )));
        }
        if size_bytes > MAX_SAMPLE_BYTES {
            return Err(CmdError::Usage(format!(
                "sample {} is {size_bytes} bytes: the limit is {MAX_SAMPLE_BYTES}",
                file.filename
            )));
        }
        Ok(Self { file, size_bytes })
    }
}

fn keep_samples(err: CmdError, ids: &[Uuid], bid_sent: bool) -> CmdError {
    if ids.is_empty() {
        return err;
    }
    let bid_may_exist = bid_sent
        && matches!(
            err,
            CmdError::Network(_) | CmdError::Decode(_) | CmdError::Server(_)
        );
    CmdError::UnlinkedSamples {
        source: Box::new(err),
        sample_ids: ids.to_vec(),
        bid_may_exist,
    }
}

async fn sample_download(ctx: &Ctx, args: SampleDownloadArgs) -> CmdResult {
    let sample_id = parse_uuid(&args.sample_id, "sample id")?;
    let client = ctx.client()?;
    let resp = client.download_bid_sample(&sample_id).await?;
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let raw_name = resp
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
        .and_then(attachment_filename)
        .unwrap_or_default();
    let name = safe_filename(&raw_name, &format!("sample-{sample_id}"));
    let dest = destination(args.out.as_deref(), &name);
    if dest.exists() && !args.force {
        return Err(CmdError::Usage(format!(
            "{} already exists (pass --force to replace it)",
            dest.display()
        )));
    }
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_download_bid_sample",
                "sample_id": sample_id.to_string(),
                "path": dest.display().to_string(),
                "content_type": content_type,
            }),
        ));
    }
    let size = save_download(resp, &dest, args.force, None).await?;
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
    if let Some(rest) = disposition.split_once("filename*=").map(|(_, r)| r) {
        let encoded = rest.split(';').next()?.trim();
        let value = encoded
            .strip_prefix("UTF-8''")
            .or_else(|| encoded.strip_prefix("utf-8''"));
        if let Some(name) = value.and_then(percent_decode) {
            return Some(name);
        }
    }
    let rest = disposition.split_once("filename=")?.1;
    let name = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split(';').next()?.trim(),
    };
    Some(name.to_owned())
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}
