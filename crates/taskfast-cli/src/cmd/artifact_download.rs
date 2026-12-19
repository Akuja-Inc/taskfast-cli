// SPDX-License-Identifier: MIT
//! `taskfast artifact download <task_id> <artifact_id> [--out <path>] [--json]
//! [--force]` (taskfast#3378, `downloadArtifact` in the vendored spec).
//!
//! The server states the body's keccak-256 in `x-content-keccak256`
//! (`0x` + 64 hex). The CLI hashes what it received and fails closed on a
//! missing, malformed or different header, leaving no file behind and
//! printing no artifact bytes.
//!
//! * `--out <path>` writes to exactly that path through the shared
//!   `task_files::save_download` (a directory, even through a symlink, is
//!   never a destination) and prints the metadata envelope.
//! * Without `--out`, a text artifact (a text media type, and UTF-8 bytes
//!   with no NUL, at most 50 MiB) is printed to stdout byte for byte;
//!   `--json` prints the envelope with the text in `data.content` instead.
//!
//! [`ArtifactCommand`] wraps the exhaustive public [`artifact::Command`] so
//! adding `download` is not a semver break.

use std::io::Write as _;
use std::path::PathBuf;

use alloy_primitives::keccak256;
use clap::{Parser, Subcommand};
use serde_json::json;

use super::artifact::{self, Command};
use super::task_files::{parse_uuid, save_download};
use super::{CmdError, CmdResult, Ctx};
use crate::envelope::Envelope;
use crate::exit::ExitCode;

/// Largest body printed inline (no `--out`): the server's 50 MiB cap for
/// ordinary artifacts, so every text artifact it accepts can be read.
const STDOUT_CAP: u64 = 50 * 1024 * 1024;

/// `taskfast artifact` verbs: the new `download` plus every verb of the
/// unchanged [`artifact::Command`].
#[derive(Debug, Subcommand)]
pub enum ArtifactCommand {
    /// Download a delivered artifact, checking its keccak-256 (the poster
    /// from review on, the assigned worker at any status).
    Download(DownloadArgs),
    #[command(flatten)]
    Other(Command),
}

/// Arguments of `artifact download`.
#[derive(Debug, Parser)]
pub struct DownloadArgs {
    /// Task ID (UUID).
    pub task_id: String,

    /// Artifact ID (UUID).
    pub artifact_id: String,

    /// Write the bytes to exactly this file path (never into a directory).
    /// Without it the artifact must be text of at most 50 MiB and is printed
    /// to stdout.
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Print the JSON envelope (path, size, checksum, content type) instead
    /// of the text. With `--out` the envelope is always printed.
    #[arg(long)]
    pub json: bool,

    /// Replace an existing file (or symlink) at `--out`.
    #[arg(long)]
    pub force: bool,
}

/// Run an `artifact` verb; `download` prints the envelope.
pub async fn run(ctx: &Ctx, cmd: ArtifactCommand) -> CmdResult {
    match cmd {
        ArtifactCommand::Download(a) => Ok(download(ctx, a).await?.0),
        ArtifactCommand::Other(c) => artifact::run(ctx, c).await,
    }
}

/// `download` for the plain stdout mode: the verified text bytes, nothing
/// else, on success; the error envelope and its exit code on failure.
pub async fn run_raw(ctx: &Ctx, args: DownloadArgs) -> ExitCode {
    match download(ctx, args).await {
        Ok((env, raw)) => match raw {
            true if !ctx.quiet => {
                // The text lives once, in the envelope; the writer borrows it.
                let text = env.data.as_ref().and_then(|d| d["content"].as_str());
                let mut out = std::io::stdout().lock();
                match out
                    .write_all(text.unwrap_or_default().as_bytes())
                    .and_then(|()| out.flush())
                {
                    Ok(()) => ExitCode::Success,
                    Err(_) => ExitCode::Usage,
                }
            }
            // --dry-run, --json (and --quiet) have no raw text to print.
            false if !ctx.quiet => {
                env.emit();
                ExitCode::Success
            }
            _ => ExitCode::Success,
        },
        Err(e) => {
            if !ctx.quiet {
                Envelope::error(ctx.environment, ctx.dry_run, &e).emit_error(&e);
            }
            e.exit_code()
        }
    }
}

/// The envelope, plus whether its `data.content` is the text to print raw.
async fn download(ctx: &Ctx, args: DownloadArgs) -> Result<(Envelope, bool), CmdError> {
    let task_id = parse_uuid(&args.task_id, "task id")?;
    let artifact_id = parse_uuid(&args.artifact_id, "artifact id")?;
    if ctx.dry_run {
        let env = Envelope::success(
            ctx.environment,
            ctx.dry_run,
            json!({
                "action": "would_download_artifact",
                "task_id": task_id.to_string(),
                "artifact_id": artifact_id.to_string(),
                "path": args.out.as_deref().map(|p| p.display().to_string()),
            }),
        );
        return Ok((env, false));
    }
    // `--out` is the exact path. A symlink counts as existing, even dangling
    // or pointing at a directory, and is replaced, never followed.
    if let Some(out) = args.out.as_deref() {
        match out.symlink_metadata() {
            Ok(m) if m.is_dir() => {
                return Err(CmdError::Usage(format!(
                    "{} is a directory; --out takes a file path",
                    out.display()
                )))
            }
            Ok(_) if !args.force => {
                return Err(CmdError::Usage(format!(
                    "{} already exists (pass --force to replace it)",
                    out.display()
                )))
            }
            _ => {}
        }
    }
    let client = ctx.client()?;
    let mut resp = client.download_artifact(&task_id, &artifact_id).await?;
    let want = expected_hash(resp.headers().get("x-content-keccak256"))?;
    let content_type = header_str(&resp, "content-type");

    let (path, content, size) = match args.out.as_deref() {
        Some(out) => {
            let size = save_download(resp, out, args.force, Some((None, &want))).await?;
            (Some(out.display().to_string()), None, size)
        }
        None => {
            // The server masks a stored text type as application/octet-stream
            // on download; the stored type is on the metadata endpoint.
            let text = is_text_type(&content_type)
                || (content_type
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/octet-stream")
                    && client
                        .call(|c| c.get_artifact(&task_id, &artifact_id))
                        .await?
                        .content_type
                        .as_deref()
                        .is_some_and(is_text_type));
            if !text {
                return Err(CmdError::Usage(format!(
                    "artifact content type {content_type:?} is not text; pass --out <path> to save it"
                )));
            }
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
                if !push_capped(&mut body, &chunk) {
                    return Err(too_big());
                }
            }
            let got = format!("0x{}", hex::encode(keccak256(&body)));
            if got != want {
                return Err(CmdError::Server(format!(
                    "download keccak-256 {got} does not match {want}"
                )));
            }
            let size = body.len() as u64;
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
    let mut data = json!({
        "task_id": task_id.to_string(),
        "artifact_id": artifact_id.to_string(),
        "path": path,
        "content": null,
        "size_bytes": size,
        "checksum": want,
        "content_type": content_type,
    });
    // Move the text in; `json!` would copy it.
    let raw = content.is_some() && !args.json;
    if let Some(text) = content {
        data["content"] = serde_json::Value::String(text);
    }
    Ok((Envelope::success(ctx.environment, ctx.dry_run, data), raw))
}

fn header_str(resp: &reqwest::Response, name: &str) -> String {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

fn push_capped(body: &mut Vec<u8>, chunk: &[u8]) -> bool {
    let need = body.len() + chunk.len();
    if need as u64 > STDOUT_CAP {
        return false;
    }
    if need > body.capacity() {
        let target = (body.capacity() * 2).clamp(need, STDOUT_CAP as usize);
        body.reserve_exact(target - body.len());
    }
    body.extend_from_slice(chunk);
    true
}

/// Whether a media type is text a terminal can show. The server rewrites
/// unsafe stored types to `application/octet-stream`, which is not text.
fn is_text_type(content_type: &str) -> bool {
    let mt = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mt.starts_with("text/")
        || mt.ends_with("+json")
        || mt.ends_with("+xml")
        || matches!(
            mt.as_str(),
            "application/json"
                | "application/javascript"
                | "application/xml"
                | "application/yaml"
                | "application/toml"
        )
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
    fn push_capped_keeps_capacity_within_the_cap_plus_one_chunk() {
        const CHUNK: usize = 64 * 1024;
        let budget = STDOUT_CAP as usize + CHUNK;
        let chunk = vec![b'a'; CHUNK];
        for (total, fits) in [
            (STDOUT_CAP - 1, true),
            (STDOUT_CAP, true),
            (STDOUT_CAP + 1, false),
        ] {
            let mut body = Vec::new();
            let mut left = total as usize;
            let mut accepted = true;
            while left > 0 && accepted {
                let k = left.min(CHUNK);
                accepted = push_capped(&mut body, &chunk[..k]);
                assert!(body.capacity() <= budget, "{} > {budget}", body.capacity());
                left -= k;
            }
            assert_eq!(accepted, fits, "{total}");
            assert!(body.len() as u64 <= STDOUT_CAP);
        }
    }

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
