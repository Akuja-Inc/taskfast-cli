// SPDX-License-Identifier: MIT
//! `taskfast task files` / `taskfast task file {download,add,delete}` —
//! the input files a poster attaches to a task (gh#3119).
//!
//! `download` streams the bytes to disk without the client's 16 MiB response
//! cap, re-sanitizes the server's filename to a bare basename, refuses to
//! overwrite without `--force`, and checks the byte count and keccak-256
//! against the file's metadata before the file appears at its final path.
//! `add` shares the artifact direct-upload path (R2 host pin included).

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use alloy_primitives::Keccak256;
use clap::{Parser, Subcommand};
use serde_json::json;
use uuid::Uuid;

use super::artifact::{upload_to, ResolvedArtifact};
use super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;

use taskfast_client::api::types::TaskInputFile;
use taskfast_client::UploadTarget;

#[derive(Debug, Parser)]
pub struct FilesArgs {
    /// Task ID (UUID).
    pub task_id: String,
}

#[derive(Debug, Subcommand)]
pub enum FileCommand {
    /// Download an input file, checking its size and keccak-256.
    Download(DownloadArgs),
    /// Poster: attach a file to a task (only until the first bid).
    Add(AddArgs),
    /// Poster: remove an input file (only until the first bid).
    Delete(DeleteArgs),
}

#[derive(Debug, Parser)]
pub struct DownloadArgs {
    pub task_id: String,

    pub file_id: String,

    /// Destination file, or an existing directory to write the file's own
    /// name into. Default: the current directory.
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Replace an existing file at the destination.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Parser)]
pub struct AddArgs {
    pub task_id: String,

    /// Path to the file to attach. Content type is inferred from extension.
    pub file: PathBuf,
}

#[derive(Debug, Parser)]
pub struct DeleteArgs {
    pub task_id: String,

    pub file_id: String,
}

pub async fn run(ctx: &Ctx, cmd: FileCommand) -> CmdResult {
    match cmd {
        FileCommand::Download(a) => download(ctx, a).await,
        FileCommand::Add(a) => add(ctx, a).await,
        FileCommand::Delete(a) => delete(ctx, a).await,
    }
}

pub async fn list(ctx: &Ctx, args: FilesArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let client = ctx.client()?;
    let resp = client.call(|c| c.list_task_input_files(&task_id)).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": task_id.to_string(),
            "files": resp.data,
            "meta": resp.meta,
        }),
    ))
}

async fn add(ctx: &Ctx, args: AddArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let file = ResolvedArtifact::from_path(&args.file)?;
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_add_task_file",
                "task_id": task_id.to_string(),
                "filename": file.filename,
                "content_type": file.content_type,
                "path": file.display_path(),
            }),
        ));
    }
    let client = ctx.client()?;
    let added: TaskInputFile =
        upload_to(ctx, &client, UploadTarget::InputFile, &task_id, &file).await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": task_id.to_string(),
            "file": {
                "id": added.id,
                "filename": added.filename,
                "content_type": added.content_type,
                "size_bytes": added.size_bytes,
                "content_hash": added.content_hash,
            },
        }),
    ))
}

async fn delete(ctx: &Ctx, args: DeleteArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let file_id = parse_uuid(&args.file_id, "file id")?;
    if ctx.dry_run {
        return Ok(Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_delete_task_file",
                "task_id": task_id.to_string(),
                "file_id": file_id.to_string(),
            }),
        ));
    }
    let client = ctx.client()?;
    client
        .call(|c| c.delete_task_input_file(&task_id, &file_id))
        .await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": task_id.to_string(),
            "file_id": file_id.to_string(),
            "deleted": true,
        }),
    ))
}

async fn download(ctx: &Ctx, args: DownloadArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let file_id = parse_uuid(&args.file_id, "file id")?;
    let client = ctx.client()?;
    let meta = client
        .call(|c| c.get_task_input_file(&task_id, &file_id))
        .await?;
    let expected_size = meta
        .size_bytes
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| CmdError::Server("input file metadata has no size_bytes".into()))?;
    let expected_hash = meta
        .content_hash
        .as_ref()
        .map(|h| h.to_string())
        .ok_or_else(|| CmdError::Server("input file metadata has no content_hash".into()))?;
    let name = safe_filename(
        meta.filename.as_deref().unwrap_or(""),
        &format!("input-{file_id}"),
    );
    let dest = destination(args.out.as_deref(), &name);
    if dest.exists() && !args.force {
        return Err(CmdError::Usage(format!(
            "{} already exists (pass --force to replace it)",
            dest.display()
        )));
    }

    let resp = client.download_task_input_file(&task_id, &file_id).await?;
    save_download(
        resp,
        &dest,
        args.force,
        Some((expected_size, &expected_hash)),
    )
    .await?;
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "path": dest.display().to_string(),
            "size_bytes": expected_size,
            "content_type": meta.content_type,
        }),
    ))
}

pub(super) async fn save_download(
    mut resp: reqwest::Response,
    dest: &Path,
    force: bool,
    expected: Option<(u64, &str)>,
) -> Result<u64, CmdError> {
    let dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let part = dir.join(format!(
        ".taskfast-{}-{}.part",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let io_err = |what: &str, e: std::io::Error| CmdError::Usage(format!("{what}: {e}"));
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(|e| io_err(&format!("create {}", part.display()), e))?;
    let streamed = stream_to(&mut resp, &mut out).await;
    drop(out);
    let verified = streamed.and_then(|(size, hash)| {
        if let Some((want_size, want_hash)) = expected {
            verify(size, &hash, want_size, want_hash)?;
        }
        Ok(size)
    });
    let size = match verified {
        Ok(size) => size,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    };
    let published = if force {
        std::fs::rename(&part, dest)
    } else {
        std::fs::hard_link(&part, dest).and_then(|()| std::fs::remove_file(&part))
    };
    if let Err(e) = published {
        let _ = std::fs::remove_file(&part);
        return Err(if e.kind() == ErrorKind::AlreadyExists {
            CmdError::Usage(format!(
                "{} already exists (pass --force to replace it)",
                dest.display()
            ))
        } else {
            io_err(&format!("write {}", dest.display()), e)
        });
    }
    Ok(size)
}

async fn stream_to(
    resp: &mut reqwest::Response,
    out: &mut std::fs::File,
) -> Result<(u64, String), CmdError> {
    let mut hasher = Keccak256::new();
    let mut size = 0u64;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| CmdError::Network(e.without_url().to_string()))?
    {
        hasher.update(&chunk);
        size += chunk.len() as u64;
        out.write_all(&chunk)
            .map_err(|e| CmdError::Usage(format!("write download: {e}")))?;
    }
    out.flush()
        .map_err(|e| CmdError::Usage(format!("write download: {e}")))?;
    Ok((size, format!("0x{}", hex::encode(hasher.finalize()))))
}

fn verify(size: u64, hash: &str, want_size: u64, want_hash: &str) -> Result<(), CmdError> {
    if size != want_size {
        return Err(CmdError::Server(format!(
            "download is {size} bytes, expected {want_size}"
        )));
    }
    if !hash.eq_ignore_ascii_case(want_hash) {
        return Err(CmdError::Server(format!(
            "download keccak-256 {hash} does not match {want_hash}"
        )));
    }
    Ok(())
}

pub(super) fn destination(out: Option<&Path>, name: &str) -> PathBuf {
    match out {
        None => PathBuf::from(name),
        Some(p) if p.is_dir() => p.join(name),
        Some(p) => p.to_path_buf(),
    }
}

/// The server's display name reduced to one safe path component: its last
/// `/` or `\` segment, with control characters dropped. `.`, `..` and an
/// empty result fall back to `fallback`.
pub(super) fn safe_filename(raw: &str, fallback: &str) -> String {
    let base: String = raw
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let base = base.trim();
    if matches!(base, "" | "." | "..") {
        fallback.to_string()
    } else {
        base.to_string()
    }
}

pub(super) fn parse_uuid(raw: &str, label: &str) -> Result<Uuid, CmdError> {
    Uuid::parse_str(raw).map_err(|e| CmdError::Usage(format!("{label} must be a UUID: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_filename_keeps_only_a_basename() {
        let id = Uuid::nil();
        for (raw, want) in [
            ("../../etc/x", "x"),
            ("..\\..\\win\\x.txt", "x.txt"),
            ("/abs/path/", "path"),
            ("a\u{0}b\nc.csv", "abc.csv"),
            ("catalog.csv", "catalog.csv"),
            ("..", "input-00000000-0000-0000-0000-000000000000"),
            ("", "input-00000000-0000-0000-0000-000000000000"),
        ] {
            assert_eq!(safe_filename(raw, &format!("input-{id}")), want, "{raw:?}");
        }
    }
}
