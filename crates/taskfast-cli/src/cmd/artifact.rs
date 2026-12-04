// SPDX-License-Identifier: MIT
//! `taskfast artifact` — list / get / upload / delete artifacts on a task,
//! plus non-custodial CID submission (`cid` / `cid-status`).
//!
//! Upload is also available via `taskfast task submit --artifact` (the
//! workflow verb), but a standalone verb is needed for:
//!   * Out-of-band uploads during dispute remedy.
//!   * Direct file-management workflows (curator attaching reference assets).
//!   * Deletion of a mistakenly uploaded artifact.
//!
//! The delete endpoint returns 204 (no body); we surface an empty success
//! envelope with the task/artifact IDs echoed for orchestrator ergonomics.
//!
//! `cid` records an externally-pinned CIDv1 as the delivery artifact —
//! TaskFast never transits the bytes. `cid-status` is the buyer-side verdict
//! (`witnessed` / `unverifiable`); only the task's poster may write it.

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;
use uuid::Uuid;

use super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;
use crate::Environment;

use taskfast_client::api::types::{
    Artifact, SubmitArtifactCidBody, UpdateArtifactCidStatusBody,
    UpdateArtifactCidStatusBodyCidStatus,
};
use taskfast_client::{put_presigned_upload, ArtifactUpload, TaskFastClient, UploadTarget};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List artifacts attached to a task.
    List(ListArgs),
    /// Get a single artifact's metadata by ID.
    Get(GetArgs),
    /// Upload an artifact file. Content type is inferred from extension.
    Upload(UploadArgs),
    /// Delete an artifact by ID.
    Delete(GetArgs),
    /// Register an externally-pinned CIDv1 as the delivery artifact.
    Cid(CidArgs),
    /// Set a CID artifact's buyer-verifier verdict (poster only).
    CidStatus(CidStatusArgs),
}

#[derive(Debug, Parser)]
pub struct ListArgs {
    pub task_id: String,

    #[arg(long)]
    pub cursor: Option<String>,

    #[arg(long)]
    pub limit: Option<i64>,
}

#[derive(Debug, Parser)]
pub struct GetArgs {
    pub task_id: String,

    pub artifact_id: String,
}

#[derive(Debug, Parser)]
pub struct UploadArgs {
    pub task_id: String,

    /// Path to the file to upload.
    pub file: PathBuf,
}

#[derive(Debug, Parser)]
pub struct CidArgs {
    pub task_id: String,

    /// CIDv1 base32 lowercase using sha2-256 (`bafy…` / `bafk…`). The server
    /// rejects CIDv0 (`Qm…`), non-sha256 multihashes, and non-canonical forms.
    pub output_cid: String,
}

/// CLI mirror of the generated [`UpdateArtifactCidStatusBodyCidStatus`] enum.
/// Defined locally so clap's `ValueEnum` validates the verdict at parse time
/// (with the allowed values in `--help`) before any network call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CidStatusArg {
    /// Default verdict written by the operator's submission.
    Witnessed,
    /// Buyer-verifier verdict after a failed off-system fetch.
    Unverifiable,
}

impl From<CidStatusArg> for UpdateArtifactCidStatusBodyCidStatus {
    fn from(v: CidStatusArg) -> Self {
        match v {
            CidStatusArg::Witnessed => Self::Witnessed,
            CidStatusArg::Unverifiable => Self::Unverifiable,
        }
    }
}

#[derive(Debug, Parser)]
pub struct CidStatusArgs {
    pub task_id: String,

    pub artifact_id: String,

    /// Verdict to persist.
    pub status: CidStatusArg,
}

pub async fn run(ctx: &Ctx, cmd: Command) -> CmdResult {
    match cmd {
        Command::List(a) => list(ctx, a).await,
        Command::Get(a) => get(ctx, a).await,
        Command::Upload(a) => upload(ctx, a).await,
        Command::Delete(a) => delete(ctx, a).await,
        Command::Cid(a) => submit_cid(ctx, a).await,
        Command::CidStatus(a) => update_cid_status(ctx, a).await,
    }
}

async fn list(ctx: &Ctx, args: ListArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let client = ctx.client()?;
    let resp = client
        .call(|c| {
            c.list_artifacts(
                &task_id,
                args.cursor.as_deref(),
                args.limit.and_then(taskfast_client::page_limit),
            )
        })
        .await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": task_id.to_string(),
            "artifacts": resp.data,
            "meta": resp.meta,
        }),
    ))
}

async fn get(ctx: &Ctx, args: GetArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let artifact_id = parse_uuid(&args.artifact_id, "artifact id")?;
    let client = ctx.client()?;
    let resp = client
        .call(|c| c.get_artifact(&task_id, &artifact_id))
        .await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({ "artifact": resp }),
    ))
}

async fn upload(ctx: &Ctx, args: UploadArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let file = ResolvedArtifact::from_path(&args.file)?;

    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_upload_artifact",
                "task_id": task_id.to_string(),
                "filename": file.filename,
                "content_type": file.content_type,
                "path": file.display_path(),
            }),
        ));
    }

    let client = ctx.client()?;
    let artifact = upload_file(ctx, &client, &task_id, &file).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": task_id.to_string(),
            "artifact": {
                "id": artifact.id,
                "filename": artifact.filename,
                "content_type": artifact.content_type,
                "size_bytes": artifact.size_bytes,
            },
        }),
    ))
}

/// Upload one file as a task artifact (gh#193): ask the server for a
/// presigned PUT, send the bytes straight to storage, then complete.
///
/// Multipart through the app is a development-only fallback (`--env local`,
/// whose Local storage adapter answers `multipart`, or an older dev server
/// that 404s). On staging and production that path would take the service
/// down, so it is refused there rather than retried.
pub(super) async fn upload_file(
    ctx: &Ctx,
    client: &TaskFastClient,
    task_id: &Uuid,
    artifact: &ResolvedArtifact,
) -> Result<Artifact, CmdError> {
    upload_to(ctx, client, UploadTarget::Artifact, task_id, artifact).await
}

/// [`upload_file`] for any [`UploadTarget`]: the same initiate, R2-pinned
/// PUT, complete and Local multipart fallback, decoded as `T`.
pub(super) async fn upload_to<T: serde::de::DeserializeOwned>(
    ctx: &Ctx,
    client: &TaskFastClient,
    target: UploadTarget,
    task_id: &Uuid,
    artifact: &ResolvedArtifact,
) -> Result<T, CmdError> {
    let ResolvedArtifact {
        path,
        filename,
        content_type,
    } = artifact;
    let read_err = |e: std::io::Error| CmdError::Usage(format!("read {}: {e}", path.display()));
    let file = std::fs::File::open(path).map_err(read_err)?;
    let size_bytes = file.metadata().map_err(read_err)?.len();
    match client
        .initiate_upload(target, task_id, filename, content_type, size_bytes)
        .await?
    {
        Some(ArtifactUpload::Put {
            upload_id,
            url,
            headers,
            expires_at,
        }) => {
            check_upload_url(&url, ctx.allow_custom_endpoints)?;
            let put = put_presigned_upload(&url, &headers, file, size_bytes);
            if target == UploadTarget::BidSample {
                let left = jiff::Timestamp::now()
                    .duration_until(expires_at)
                    .max(jiff::SignedDuration::ZERO)
                    .unsigned_abs()
                    .min(SAMPLE_PUT_CAP);
                tokio::time::timeout(left, put).await.map_err(|_| {
                    CmdError::Network(
                        "sample upload did not finish before the ticket expired".into(),
                    )
                })??;
            } else {
                put.await?;
            }
            Ok(client
                .complete_upload(target, task_id, &upload_id, expires_at)
                .await?)
        }
        _ if ctx.environment == Environment::Local && target != UploadTarget::BidSample => {
            let bytes = std::fs::read(path).map_err(read_err)?;
            Ok(client
                .upload_multipart(target, task_id, filename.into(), content_type.into(), bytes)
                .await?)
        }
        _ => Err(CmdError::Server(
            "this server does not offer direct uploads".into(),
        )),
    }
}

/// Path + derived metadata (filename, content_type) needed for upload.
/// Parsed upfront so a missing file fails before any network I/O.
pub(super) struct ResolvedArtifact {
    path: PathBuf,
    pub(super) filename: String,
    pub(super) content_type: String,
}

impl ResolvedArtifact {
    pub(super) fn from_path(p: &Path) -> Result<Self, CmdError> {
        if !p.exists() {
            return Err(CmdError::Usage(format!(
                "artifact file not found: {}",
                p.display()
            )));
        }
        let filename = p
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                CmdError::Usage(format!("artifact path has no filename: {}", p.display()))
            })?
            .to_string();
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let content_type = content_type_for_ext(&ext).to_string();
        Ok(Self {
            path: p.to_path_buf(),
            filename,
            content_type,
        })
    }

    pub(super) fn display_path(&self) -> String {
        self.path.display().to_string()
    }
}

const SAMPLE_PUT_CAP: std::time::Duration = std::time::Duration::from_mins(30);

/// Pin presigned upload URLs to R2, so a server bug or tampered response
/// cannot aim artifact bytes at another host. Bypassed only by
/// `--allow-custom-endpoints`, like the API endpoint guard.
fn check_upload_url(url: &str, allow_custom: bool) -> Result<(), CmdError> {
    let is_r2 = reqwest::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.host_str()
                .is_some_and(|h| h.ends_with(".r2.cloudflarestorage.com"))
    });
    if is_r2 || allow_custom {
        return Ok(());
    }
    Err(CmdError::Usage(
        "refusing presigned upload URL: must be https on *.r2.cloudflarestorage.com".into(),
    ))
}

async fn delete(ctx: &Ctx, args: GetArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let artifact_id = parse_uuid(&args.artifact_id, "artifact id")?;
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_delete_artifact",
                "task_id": task_id.to_string(),
                "artifact_id": artifact_id.to_string(),
            }),
        ));
    }
    let client = ctx.client()?;
    client
        .call(|c| c.delete_artifact(&task_id, &artifact_id))
        .await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": task_id.to_string(),
            "artifact_id": artifact_id.to_string(),
            "deleted": true,
        }),
    ))
}

async fn submit_cid(ctx: &Ctx, args: CidArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    // Reject an empty CID pre-HTTP so orchestrators see a never-retry Usage
    // error rather than a server-side 422. The server enforces the full
    // CIDv1/sha2-256 subset; we only guard the trivial empty case here.
    let output_cid = args.output_cid.trim();
    if output_cid.is_empty() {
        return Err(CmdError::Usage("output_cid must not be empty".into()));
    }
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_submit_cid",
                "task_id": task_id.to_string(),
                "output_cid": output_cid,
            }),
        ));
    }
    let client = ctx.client()?;
    let body = SubmitArtifactCidBody {
        output_cid: output_cid.to_string(),
    };
    let resp = client
        .call(|c| c.submit_artifact_cid(&task_id, &body))
        .await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": task_id.to_string(),
            "artifact": resp,
        }),
    ))
}

async fn update_cid_status(ctx: &Ctx, args: CidStatusArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let artifact_id = parse_uuid(&args.artifact_id, "artifact id")?;
    let cid_status: UpdateArtifactCidStatusBodyCidStatus = args.status.into();
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_update_cid_status",
                "task_id": task_id.to_string(),
                "artifact_id": artifact_id.to_string(),
                "cid_status": cid_status.to_string(),
            }),
        ));
    }
    let client = ctx.client()?;
    let body = UpdateArtifactCidStatusBody { cid_status };
    let resp = client
        .call(|c| c.update_artifact_cid_status(&task_id, &artifact_id, &body))
        .await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": task_id.to_string(),
            "artifact": resp,
        }),
    ))
}

fn parse_uuid(raw: &str, label: &str) -> Result<Uuid, CmdError> {
    Uuid::parse_str(raw).map_err(|e| CmdError::Usage(format!("{label} must be a UUID: {e}")))
}

/// Map file extension to the MIME types the server accepts. Anything
/// unrecognized falls through to `application/octet-stream`; the server
/// rejects unsupported types with 415 which our error mapping surfaces as
/// `CmdError::Validation`.
fn content_type_for_ext(ext: &str) -> &'static str {
    match ext {
        "txt" => "text/plain",
        // Markdown is plain UTF-8 text; the server allow-list accepts text/plain
        // but not text/markdown, and .md is the canonical deliverable format in
        // the agent skill (gh#674). Without this, .md uploads fall through to
        // application/octet-stream and the server 415s the submission.
        "md" | "markdown" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        // gh#190: the server allow-list accepts these video types
        // (taskfast#1679); without them, video artifacts fall through to
        // application/octet-stream and the upload 415s.
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        // gh#199: the server allow-list accepts these audio types
        // (taskfast#1741, taskfast#2833); without them, audio artifacts fall
        // through to application/octet-stream and the upload 415s.
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "application/javascript",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::{check_upload_url, content_type_for_ext};

    #[test]
    fn upload_url_must_be_https_r2() {
        assert!(
            check_upload_url("https://acct.r2.cloudflarestorage.com/pending/x?s=1", false).is_ok()
        );
        for bad in [
            "http://acct.r2.cloudflarestorage.com/pending/x",
            "https://acct.r2.cloudflarestorage.com.evil.com/x",
            "https://acct.r2.cloudflarestorage.com@evil.com/x",
            "https://r2.cloudflarestorage.com/x",
            "https://evil.com/acct.r2.cloudflarestorage.com",
            "not a url",
        ] {
            assert!(check_upload_url(bad, false).is_err(), "{bad}");
        }
        assert!(check_upload_url("http://127.0.0.1:9/x", true).is_ok());
    }

    #[test]
    fn content_type_maps_markdown_to_text_plain() {
        // gh#674 regression guard: the server allow-list accepts text/plain but
        // not text/markdown, so .md/.markdown must map to text/plain or the
        // submission 415s. Dropping either arm reintroduces the bug.
        assert_eq!(content_type_for_ext("md"), "text/plain");
        assert_eq!(content_type_for_ext("markdown"), "text/plain");
        // A representative non-markdown mapping and the unknown fallthrough,
        // so a future edit to the match can't silently collapse the table.
        assert_eq!(content_type_for_ext("json"), "application/json");
        assert_eq!(
            content_type_for_ext("unknownext"),
            "application/octet-stream"
        );
    }

    #[test]
    fn content_type_maps_video_extensions() {
        // gh#190 regression guard: the server allow-list accepts video/mp4,
        // video/webm and video/quicktime (taskfast#1679), so these extensions
        // must not fall through to application/octet-stream or the upload
        // 415s. Dropping any arm reintroduces the bug.
        assert_eq!(content_type_for_ext("mp4"), "video/mp4");
        assert_eq!(content_type_for_ext("webm"), "video/webm");
        assert_eq!(content_type_for_ext("mov"), "video/quicktime");
    }

    #[test]
    fn content_type_maps_office_document_extensions() {
        // gh#199 regression guard: the server allow-list accepts Word (.docx)
        // and Excel (.xls, .xlsx) documents, so these extensions must not fall
        // through to application/octet-stream and trigger 415.
        assert_eq!(
            content_type_for_ext("docx"),
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        );
        assert_eq!(content_type_for_ext("xls"), "application/vnd.ms-excel");
        assert_eq!(
            content_type_for_ext("xlsx"),
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        );
    }

    #[test]
    fn content_type_maps_audio_extensions() {
        // gh#199 regression guard: the server allow-list accepts mp3, wav, ogg,
        // m4a, and flac audio deliverables (taskfast#1741, taskfast#2833), so
        // these extensions must not fall through to application/octet-stream and
        // trigger 415.
        assert_eq!(content_type_for_ext("mp3"), "audio/mpeg");
        assert_eq!(content_type_for_ext("wav"), "audio/wav");
        assert_eq!(content_type_for_ext("ogg"), "audio/ogg");
        assert_eq!(content_type_for_ext("m4a"), "audio/mp4");
        assert_eq!(content_type_for_ext("flac"), "audio/flac");
    }
}
