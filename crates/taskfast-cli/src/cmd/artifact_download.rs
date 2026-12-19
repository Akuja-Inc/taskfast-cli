// SPDX-License-Identifier: MIT
//! `taskfast artifact download <task_id> <artifact_id> [--out <path>] [--force]`
//! (taskfast#3378).
//!
//! The server states the body's keccak-256 in `x-content-keccak256`
//! (`0x` + 64 hex). The CLI hashes what it received and fails closed on a
//! missing, malformed or different header, leaving no file behind.
//! With `--out` the bytes stream to disk through the shared
//! `task_files::save_download`. Without it the bytes must be UTF-8 text of at
//! most 16 MiB and come back as `data.content`.
//!
//! [`ArtifactCommand`] wraps the exhaustive public [`artifact::Command`] so
//! adding `download` is not a semver break.

use std::path::PathBuf;

use alloy_primitives::keccak256;
use clap::{Parser, Subcommand};
use serde_json::json;

use super::artifact::{self, Command};
use super::task_files::{destination, parse_uuid, safe_filename, save_download};
use super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;

/// Largest body returned inline in the envelope (no `--out`).
const STDOUT_CAP: u64 = 16 * 1024 * 1024;

#[derive(Debug, Subcommand)]
pub enum ArtifactCommand {
    /// Download a delivered artifact, checking its keccak-256.
    Download(DownloadArgs),
    #[command(flatten)]
    Other(Command),
}

#[derive(Debug, Parser)]
pub struct DownloadArgs {
    pub task_id: String,

    pub artifact_id: String,

    /// Destination file, or an existing directory to write the artifact's own
    /// name into. Without it the artifact must be UTF-8 text of at most
    /// 16 MiB and is returned as `data.content`.
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Replace an existing file at the destination.
    #[arg(long)]
    pub force: bool,
}

pub async fn run(ctx: &Ctx, cmd: ArtifactCommand) -> CmdResult {
    match cmd {
        ArtifactCommand::Download(a) => download(ctx, a).await,
        ArtifactCommand::Other(c) => artifact::run(ctx, c).await,
    }
}

async fn download(ctx: &Ctx, args: DownloadArgs) -> CmdResult {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let artifact_id = parse_uuid(&args.artifact_id, "artifact id")?;
    // A symlink counts as existing even when dangling, and is never followed.
    if let Some(out) = args.out.as_deref().filter(|p| !p.is_dir()) {
        if !args.force && out.symlink_metadata().is_ok() {
            return Err(CmdError::Usage(format!(
                "{} already exists (pass --force to replace it)",
                out.display()
            )));
        }
    }
    let client = ctx.client()?;
    let mut resp = client.download_artifact(&task_id, &artifact_id).await?;
    let want = expected_hash(resp.headers().get("x-content-keccak256"))?;
    let content_type = header_str(&resp, "content-type");

    let (path, content, size) = match args.out.as_deref() {
        Some(out) => {
            let name = safe_filename(
                &filename_from_disposition(&header_str(&resp, "content-disposition")),
                &format!("artifact-{artifact_id}"),
            );
            let dest = destination(Some(out), &name);
            let size = save_download(resp, &dest, args.force, Some((None, &want))).await?;
            (Some(dest.display().to_string()), None, size)
        }
        None => {
            let too_big = || {
                CmdError::Usage(format!(
                    "artifact is larger than {} MiB; pass --out <path> to save it",
                    STDOUT_CAP / (1024 * 1024)
                ))
            };
            if resp.content_length().is_some_and(|n| n > STDOUT_CAP) {
                return Err(too_big());
            }
            let mut body = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| CmdError::Network(e.without_url().to_string()))?
            {
                if (body.len() + chunk.len()) as u64 > STDOUT_CAP {
                    return Err(too_big());
                }
                body.extend_from_slice(&chunk);
            }
            let got = format!("0x{}", hex::encode(keccak256(&body)));
            if got != want {
                return Err(CmdError::Server(format!(
                    "download keccak-256 {got} does not match {want}"
                )));
            }
            let size = body.len() as u64;
            // ponytail: the text rule is the bytes (UTF-8, no NUL), not content-type.
            let text = String::from_utf8(body)
                .ok()
                .filter(|t| !t.contains('\0'))
                .ok_or_else(|| {
                    CmdError::Usage(
                        "artifact is not UTF-8 text; pass --out <path> to save it".into(),
                    )
                })?;
            (None, Some(text), size)
        }
    };
    Ok(Envelope::success(
        ctx.environment,
        ctx.dry_run,
        json!({
            "task_id": task_id.to_string(),
            "artifact_id": artifact_id.to_string(),
            "path": path,
            "content": content,
            "size_bytes": size,
            "checksum": want,
            "content_type": content_type,
        }),
    ))
}

fn header_str(resp: &reqwest::Response, name: &str) -> String {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// `attachment; filename="x"` -> `x`; empty when absent.
fn filename_from_disposition(v: &str) -> String {
    v.split("filename=")
        .nth(1)
        .map(|f| f.trim().trim_matches('"').to_string())
        .unwrap_or_default()
}

/// The header as lowercase `0x` + 64 hex, or a server error: the CLI never
/// saves bytes it cannot check.
fn expected_hash(v: Option<&reqwest::header::HeaderValue>) -> Result<String, CmdError> {
    let raw = v
        .ok_or_else(|| CmdError::Server("response has no x-content-keccak256 header".into()))?
        .to_str()
        .unwrap_or("");
    match raw.strip_prefix("0x") {
        Some(h) if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(raw.to_ascii_lowercase())
        }
        _ => Err(CmdError::Server(format!(
            "malformed x-content-keccak256 header: {raw:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn malformed_checksum_header_fails() {
        let ok = format!("0x{}", "ab".repeat(32));
        let hv = |s: &str| HeaderValue::from_str(s).unwrap();
        assert_eq!(expected_hash(Some(&hv(&ok))).unwrap(), ok);
        assert_eq!(
            expected_hash(Some(&hv(&ok.to_uppercase().replace("0X", "0x")))).unwrap(),
            ok
        );
        for bad in [
            String::new(),
            "ab".repeat(32),
            format!("0x{}", "a".repeat(63)),
            format!("0x{}", "g".repeat(64)),
        ] {
            assert!(
                matches!(expected_hash(Some(&hv(&bad))), Err(CmdError::Server(_))),
                "{bad:?}"
            );
        }
        assert!(matches!(expected_hash(None), Err(CmdError::Server(_))));
    }

    #[test]
    fn artifact_command_parses_download_and_existing_verbs() {
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            c: ArtifactCommand,
        }
        let p = |a: &[&str]| Cli::try_parse_from(std::iter::once("t").chain(a.iter().copied()));
        let t = "11111111-1111-1111-1111-111111111111";
        match p(&["download", t, t, "--out", "p", "--force"]).unwrap().c {
            ArtifactCommand::Download(d) => {
                assert_eq!(d.out.as_deref(), Some(std::path::Path::new("p")));
                assert!(d.force);
            }
            other => panic!("{other:?}"),
        }
        for args in [
            vec!["list", t],
            vec!["get", t, t],
            vec!["upload", t, "f"],
            vec!["delete", t, t],
            vec!["cid", t, "bafy"],
            vec!["cid-status", t, t, "witnessed"],
        ] {
            assert!(
                matches!(p(&args).unwrap().c, ArtifactCommand::Other(_)),
                "{args:?}"
            );
        }
    }
}
