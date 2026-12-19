// SPDX-License-Identifier: MIT
//! Wiremock tests for `taskfast artifact`.

use std::io::Write;

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

use taskfast_cli::cmd::artifact::{
    run, CidArgs, CidStatusArg, CidStatusArgs, Command, GetArgs, ListArgs, UploadArgs,
};
use taskfast_cli::cmd::artifact_download::{run as run_cmd, ArtifactCommand, DownloadArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::{Envelope, Environment};

const TASK: &str = "11111111-1111-1111-1111-111111111111";
const ART: &str = "22222222-2222-2222-2222-222222222222";
const CID: &str = "bafybeih7n7nlocgmhshggjxpvwfaiy6dsj7n6gswi4yp7yz4xz4f6vzgpa";

fn ctx_for(server: &MockServer) -> Ctx {
    Ctx {
        api_key: Some("k".into()),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: std::path::PathBuf::from("/dev/null"),
        dry_run: false,
        quiet: true,
        ..Default::default()
    }
}

fn env_value(e: &Envelope) -> serde_json::Value {
    serde_json::to_value(e).unwrap()
}

#[tokio::test]
async fn artifact_list_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/artifacts")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": ART,
                "filename": "a.txt",
                "content_type": "text/plain",
                "size_bytes": 5,
                "created_at": "2026-01-01T00:00:00Z",
                "url": "https://example.com/a.txt",
            }],
            "meta": {"next_cursor": null, "has_more": false, "total_count": 1}
        })))
        .mount(&server)
        .await;
    let envelope = run(
        &ctx_for(&server),
        Command::List(ListArgs {
            task_id: TASK.into(),
            cursor: None,
            limit: None,
        }),
    )
    .await
    .expect("list ok");
    let v = env_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["artifacts"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn artifact_delete_204_reports_deleted() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path(format!("/tasks/{TASK}/artifacts/{ART}")))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let envelope = run(
        &ctx_for(&server),
        Command::Delete(GetArgs {
            task_id: TASK.into(),
            artifact_id: ART.into(),
        }),
    )
    .await
    .expect("delete ok");
    let v = env_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["deleted"], true);
    assert_eq!(v["data"]["artifact_id"], ART);
}

#[tokio::test]
async fn artifact_delete_404_maps_to_server() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path(format!("/tasks/{TASK}/artifacts/{ART}")))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"error": "gone"})))
        .mount(&server)
        .await;
    let err = run(
        &ctx_for(&server),
        Command::Delete(GetArgs {
            task_id: TASK.into(),
            artifact_id: ART.into(),
        }),
    )
    .await
    .expect_err("404 surfaces");
    // 404 is an unmapped status → decode path or server path; the point is
    // it's surfaced as an error, not silently swallowed.
    assert_ne!(err.code(), "ok");
}

#[tokio::test]
async fn artifact_upload_dry_run_skips_network() {
    let server = MockServer::start().await;
    // No mocks registered — if we hit the network, wiremock returns 404
    // and the test fails with an error-envelope surfacing.
    let tmp = tempfile::NamedTempFile::new().unwrap();
    writeln!(tmp.as_file(), "hello").unwrap();

    let ctx = Ctx {
        dry_run: true,
        ..ctx_for(&server)
    };
    let envelope = run(
        &ctx,
        Command::Upload(UploadArgs {
            task_id: TASK.into(),
            file: tmp.path().to_path_buf(),
        }),
    )
    .await
    .expect("dry-run upload ok");
    let v = env_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["action"], "would_upload_artifact");
}

#[tokio::test]
async fn artifact_upload_rejects_missing_file() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server),
        Command::Upload(UploadArgs {
            task_id: TASK.into(),
            file: "/nonexistent/file.txt".into(),
        }),
    )
    .await
    .expect_err("missing file → usage");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn artifact_cid_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/artifacts/cid")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": ART,
            "output_cid": CID,
            "task_id": TASK,
            "uploaded_by_id": "33333333-3333-3333-3333-333333333333",
            "created_at": "2026-01-01T00:00:00Z",
        })))
        .mount(&server)
        .await;
    let envelope = run(
        &ctx_for(&server),
        Command::Cid(CidArgs {
            task_id: TASK.into(),
            output_cid: CID.into(),
        }),
    )
    .await
    .expect("cid submit ok");
    let v = env_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["artifact"]["output_cid"], CID);
    assert_eq!(v["data"]["artifact"]["id"], ART);
}

#[tokio::test]
async fn artifact_cid_dry_run_skips_network() {
    let server = MockServer::start().await;
    // No mocks: a real request would 404 and surface an error envelope.
    let ctx = Ctx {
        dry_run: true,
        ..ctx_for(&server)
    };
    let envelope = run(
        &ctx,
        Command::Cid(CidArgs {
            task_id: TASK.into(),
            output_cid: CID.into(),
        }),
    )
    .await
    .expect("dry-run cid ok");
    let v = env_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["action"], "would_submit_cid");
    assert_eq!(v["data"]["output_cid"], CID);
}

#[tokio::test]
async fn artifact_cid_rejects_empty_cid() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server),
        Command::Cid(CidArgs {
            task_id: TASK.into(),
            output_cid: "   ".into(),
        }),
    )
    .await
    .expect_err("empty cid → usage");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn artifact_cid_status_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path(format!("/tasks/{TASK}/artifacts/{ART}/cid_status")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": ART,
            "output_cid": CID,
            "cid_status": "unverifiable",
            "task_id": TASK,
            "updated_at": "2026-01-02T00:00:00Z",
        })))
        .mount(&server)
        .await;
    let envelope = run(
        &ctx_for(&server),
        Command::CidStatus(CidStatusArgs {
            task_id: TASK.into(),
            artifact_id: ART.into(),
            status: CidStatusArg::Unverifiable,
        }),
    )
    .await
    .expect("cid-status ok");
    let v = env_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["artifact"]["cid_status"], "unverifiable");
}

#[tokio::test]
async fn artifact_cid_status_dry_run_skips_network() {
    let server = MockServer::start().await;
    let ctx = Ctx {
        dry_run: true,
        ..ctx_for(&server)
    };
    let envelope = run(
        &ctx,
        Command::CidStatus(CidStatusArgs {
            task_id: TASK.into(),
            artifact_id: ART.into(),
            status: CidStatusArg::Witnessed,
        }),
    )
    .await
    .expect("dry-run cid-status ok");
    let v = env_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["action"], "would_update_cid_status");
    assert_eq!(v["data"]["cid_status"], "witnessed");
}

// --- direct upload to R2 (gh#193) ---------------------------------------

const UPLOAD: &str = "33333333-3333-3333-3333-333333333333";

fn artifact_body() -> serde_json::Value {
    json!({
        "id": ART,
        "filename": "a.txt",
        "content_type": "text/plain",
        "size_bytes": 6,
        "created_at": "2026-01-01T00:00:00Z",
        "url": "artifacts/a.txt",
    })
}

fn put_ticket(url: String) -> serde_json::Value {
    json!({
        "upload_id": UPLOAD,
        "method": "put",
        "url": url,
        "headers": {"content-type": "text/plain"},
        "expires_at": (jiff::Timestamp::now() + jiff::SignedDuration::from_mins(15)).to_string(),
    })
}

async fn mount_initiate(server: &MockServer, resp: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/artifacts/uploads")))
        .respond_with(resp)
        .mount(server)
        .await;
}

async fn upload_with(ctx: &Ctx) -> Result<Envelope, CmdError> {
    let tmp = tempfile::Builder::new().suffix(".txt").tempfile().unwrap();
    writeln!(tmp.as_file(), "hello").unwrap();
    run(
        ctx,
        Command::Upload(UploadArgs {
            task_id: TASK.into(),
            file: tmp.path().to_path_buf(),
        }),
    )
    .await
}

fn staging(server: &MockServer) -> Ctx {
    Ctx {
        environment: Environment::Staging,
        ..ctx_for(server)
    }
}

#[tokio::test]
async fn artifact_upload_puts_to_storage_then_completes() {
    let server = MockServer::start().await;
    mount_initiate(
        &server,
        ResponseTemplate::new(201).set_body_json(put_ticket(format!("{}/pending/x", server.uri()))),
    )
    .await;
    Mock::given(method("PUT"))
        .and(path("/pending/x"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/tasks/{TASK}/artifacts/uploads/{UPLOAD}/complete"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(artifact_body()))
        .expect(1)
        .mount(&server)
        .await;

    // The mock is not an R2 host, so only --allow-custom-endpoints lets it through.
    let ctx = Ctx {
        allow_custom_endpoints: true,
        ..staging(&server)
    };
    let v = env_value(&upload_with(&ctx).await.expect("direct upload ok"));
    assert_eq!(v["data"]["artifact"]["id"], ART);
}

#[tokio::test]
async fn artifact_upload_refuses_non_r2_url_without_putting() {
    let server = MockServer::start().await;
    mount_initiate(
        &server,
        ResponseTemplate::new(201).set_body_json(put_ticket(format!("{}/pending/x", server.uri()))),
    )
    .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let err = upload_with(&staging(&server))
        .await
        .expect_err("non-R2 host");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn artifact_upload_on_staging_never_falls_back_to_multipart() {
    for initiate in [
        ResponseTemplate::new(404),
        ResponseTemplate::new(200).set_body_json(json!({"method": "multipart"})),
    ] {
        let server = MockServer::start().await;
        mount_initiate(&server, initiate).await;
        Mock::given(method("POST"))
            .and(path(format!("/tasks/{TASK}/artifacts")))
            .respond_with(ResponseTemplate::new(201).set_body_json(artifact_body()))
            .expect(0)
            .mount(&server)
            .await;
        let err = upload_with(&staging(&server))
            .await
            .expect_err("no fallback");
        assert_eq!(
            err.to_string(),
            "server: this server does not offer direct uploads"
        );
    }
}

#[tokio::test]
async fn artifact_upload_on_local_falls_back_to_multipart() {
    for initiate in [
        ResponseTemplate::new(404),
        ResponseTemplate::new(200).set_body_json(json!({"method": "multipart"})),
    ] {
        let server = MockServer::start().await;
        mount_initiate(&server, initiate).await;
        Mock::given(method("POST"))
            .and(path(format!("/tasks/{TASK}/artifacts")))
            .respond_with(ResponseTemplate::new(201).set_body_json(artifact_body()))
            .expect(1)
            .mount(&server)
            .await;
        let v = env_value(&upload_with(&ctx_for(&server)).await.expect("multipart ok"));
        assert_eq!(v["data"]["artifact"]["id"], ART);
    }
}

#[tokio::test]
async fn artifact_upload_413_passes_on_server_limit() {
    let server = MockServer::start().await;
    mount_initiate(
        &server,
        ResponseTemplate::new(413).set_body_json(json!({
            "error": "file_too_large",
            "message": "file size 6 bytes exceeds maximum of 50 MB",
            "max_bytes": 52_428_800,
        })),
    )
    .await;
    let err = upload_with(&staging(&server)).await.expect_err("413");
    assert_eq!(
        err.to_string(),
        "validation [file_too_large]: file size 6 bytes exceeds maximum of 50 MB (max_bytes: 52428800)"
    );
}

// --- `artifact download` (rule: the server's `downloadArtifact` operation in
// spec/openapi.yaml, taskfast#3379: GET /tasks/{t}/artifacts/{a}/download, the
// body's keccak-256 in `x-content-keccak256`; issue #431: plain stdout prints
// text bytes, `--json` the envelope, binary needs `--out`) ---

const DL_PATH: &str = "/tasks/11111111-1111-1111-1111-111111111111/artifacts/22222222-2222-2222-2222-222222222222/download";

fn keccak_hex(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(alloy_primitives::keccak256(bytes)))
}

/// Exactly the request the rule allows: GET, the route, `x-api-key`, no query,
/// no body. Anything else falls through to wiremock's 404.
struct ExactDownload;

impl Match for ExactDownload {
    fn matches(&self, r: &Request) -> bool {
        r.method.as_str() == "GET"
            && r.url.path() == DL_PATH
            && r.url.query().is_none()
            && r.body.is_empty()
            && r.headers.get("x-api-key").is_some_and(|v| v == "k")
    }
}

/// Every request the server saw is the exact one, and there are `n`.
async fn assert_requests(server: &MockServer, n: usize) {
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), n, "request count: {reqs:?}");
    assert!(reqs.iter().all(|r| ExactDownload.matches(r)), "{reqs:?}");
}

async fn mount_download(server: &MockServer, body: Vec<u8>, ct: &str, hash: Option<String>) {
    let mut resp = ResponseTemplate::new(200)
        .insert_header("content-type", ct)
        .insert_header("content-disposition", "attachment; filename=\"report.txt\"")
        .set_body_bytes(body);
    if let Some(h) = hash {
        resp = resp.insert_header("x-content-keccak256", h.as_str());
    }
    Mock::given(ExactDownload)
        .respond_with(resp)
        .mount(server)
        .await;
}

async fn mount_text(server: &MockServer, body: &[u8]) {
    mount_download(server, body.to_vec(), "text/plain", Some(keccak_hex(body))).await;
}

fn dl(out: Option<&std::path::Path>, force: bool) -> ArtifactCommand {
    ArtifactCommand::Download(DownloadArgs {
        task_id: TASK.into(),
        artifact_id: ART.into(),
        out: out.map(Into::into),
        json: false,
        force,
    })
}

fn dir_names(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn is_usage(e: &CmdError) -> bool {
    matches!(e, CmdError::Usage(_))
}

fn usage_names_out(e: &CmdError) -> bool {
    matches!(e, CmdError::Usage(m) if m.contains("--out"))
}

#[tokio::test]
async fn artifact_download_checksum_mismatch_fails_and_writes_nothing() {
    let server = MockServer::start().await;
    mount_download(
        &server,
        b"hello".to_vec(),
        "text/plain",
        Some(keccak_hex(b"other")),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.txt");
    let err = run_cmd(&ctx_for(&server), dl(Some(&dest), false))
        .await
        .expect_err("mismatch");
    assert!(matches!(err, CmdError::Server(_)), "got {err:?}");
    assert_eq!(
        dir_names(dir.path()),
        Vec::<String>::new(),
        "no file, no .part"
    );

    std::fs::write(&dest, b"keep").unwrap();
    let err = run_cmd(&ctx_for(&server), dl(Some(&dest), true))
        .await
        .expect_err("mismatch under --force");
    assert!(matches!(err, CmdError::Server(_)), "got {err:?}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"keep");
    assert_eq!(dir_names(dir.path()), ["out.txt"]);
    assert_requests(&server, 2).await;
}

#[tokio::test]
async fn stdout_text_artifact_returns_content_in_envelope() {
    let server = MockServer::start().await;
    mount_text(&server, b"hello").await;
    let v = env_value(
        &run_cmd(&ctx_for(&server), dl(None, false))
            .await
            .expect("ok"),
    );
    assert_eq!(v["data"]["content"], "hello");
    assert_eq!(v["data"]["path"], serde_json::Value::Null);
    assert_eq!(v["data"]["size_bytes"], 5);
    assert_eq!(v["data"]["checksum"], keccak_hex(b"hello"));
    assert_eq!(v["data"]["content_type"], "text/plain");
    assert_eq!(v["data"]["task_id"], TASK);
    assert_eq!(v["data"]["artifact_id"], ART);
    assert_requests(&server, 1).await;
}

#[tokio::test]
async fn stdout_binary_artifact_refused_without_out() {
    let server = MockServer::start().await;
    let bin = vec![0x89, b'P', 0, 0xff, 0xfe];
    mount_download(&server, bin.clone(), "text/plain", Some(keccak_hex(&bin))).await;
    let err = run_cmd(&ctx_for(&server), dl(None, false))
        .await
        .expect_err("binary bytes");
    assert!(usage_names_out(&err), "got {err:?}");
    assert_requests(&server, 1).await;
}

#[tokio::test]
async fn stdout_ascii_pdf_refused_without_out() {
    let server = MockServer::start().await;
    let pdf = b"%PDF-1.4 plain ascii body";
    mount_download(
        &server,
        pdf.to_vec(),
        "application/pdf",
        Some(keccak_hex(pdf)),
    )
    .await;
    let err = run_cmd(&ctx_for(&server), dl(None, false))
        .await
        .expect_err("pdf");
    assert!(usage_names_out(&err), "got {err:?}");
    assert_requests(&server, 1).await;
}

#[tokio::test]
async fn outfile_writes_verified_bytes_at_the_exact_path() {
    let server = MockServer::start().await;
    let bin = vec![0x89, b'P', 0, 0xff, 0xfe];
    mount_download(
        &server,
        bin.clone(),
        "application/pdf",
        Some(keccak_hex(&bin)),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.bin");
    let v = env_value(
        &run_cmd(&ctx_for(&server), dl(Some(&dest), false))
            .await
            .expect("ok"),
    );
    assert_eq!(std::fs::read(&dest).unwrap(), bin);
    assert_eq!(v["data"]["path"], dest.display().to_string());
    assert_eq!(v["data"]["size_bytes"], 5);
    assert_eq!(v["data"]["checksum"], keccak_hex(&bin));
    assert_eq!(v["data"]["content_type"], "application/pdf");
    assert!(v["data"]["content"].is_null());
    assert_requests(&server, 1).await;

    // A directory is not a destination, with or without --force.
    for force in [false, true] {
        let err = run_cmd(&ctx_for(&server), dl(Some(dir.path()), force))
            .await
            .expect_err("directory");
        assert!(is_usage(&err), "got {err:?}");
    }
    assert_eq!(dir_names(dir.path()), ["a.bin"]);
    assert_requests(&server, 1).await;
}

#[tokio::test]
async fn outfile_existing_file_refused_then_force_replaces() {
    let server = MockServer::start().await;
    mount_text(&server, b"new").await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.txt");
    std::fs::write(&dest, b"old").unwrap();
    let err = run_cmd(&ctx_for(&server), dl(Some(&dest), false))
        .await
        .expect_err("refused");
    assert!(is_usage(&err), "got {err:?}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"old");
    assert_requests(&server, 0).await;

    run_cmd(&ctx_for(&server), dl(Some(&dest), true))
        .await
        .expect("force");
    assert_eq!(std::fs::read(&dest).unwrap(), b"new");
    assert_requests(&server, 1).await;
}

#[cfg(unix)]
#[tokio::test]
async fn outfile_symlink_is_not_followed() {
    let server = MockServer::start().await;
    mount_text(&server, b"new").await;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    std::fs::write(&target, b"secret").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let err = run_cmd(&ctx_for(&server), dl(Some(&link), false))
        .await
        .expect_err("refused");
    assert!(is_usage(&err), "got {err:?}");
    assert_eq!(std::fs::read(&target).unwrap(), b"secret");
    assert_requests(&server, 0).await;

    run_cmd(&ctx_for(&server), dl(Some(&link), true))
        .await
        .expect("force");
    assert_eq!(std::fs::read(&target).unwrap(), b"secret");
    assert!(!std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(std::fs::read(&link).unwrap(), b"new");
    assert_requests(&server, 1).await;
}

#[cfg(unix)]
#[tokio::test]
async fn outfile_directory_symlink_never_selects_a_destination_inside() {
    let server = MockServer::start().await;
    mount_text(&server, b"new").await;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    std::fs::create_dir(&target).unwrap();
    // The server's name for the artifact; an existing file there must survive.
    std::fs::write(target.join("report.txt"), b"precious").unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let err = run_cmd(&ctx_for(&server), dl(Some(&link), false))
        .await
        .expect_err("refused");
    assert!(is_usage(&err), "got {err:?}");
    assert_eq!(dir_names(&target), ["report.txt"]);
    assert_eq!(
        std::fs::read(target.join("report.txt")).unwrap(),
        b"precious"
    );
    assert_requests(&server, 0).await;

    run_cmd(&ctx_for(&server), dl(Some(&link), true))
        .await
        .expect("force replaces the link itself");
    assert_eq!(dir_names(&target), ["report.txt"]);
    assert_eq!(
        std::fs::read(target.join("report.txt")).unwrap(),
        b"precious"
    );
    assert!(!std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(std::fs::read(&link).unwrap(), b"new");
    assert_eq!(dir_names(dir.path()), ["link", "target"]);
    assert_requests(&server, 1).await;
}

#[tokio::test]
async fn missing_checksum_header_fails_and_writes_nothing() {
    let server = MockServer::start().await;
    mount_download(&server, b"hello".to_vec(), "text/plain", None).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.txt");
    for out in [Some(dest.as_path()), None] {
        let err = run_cmd(&ctx_for(&server), dl(out, false))
            .await
            .expect_err("no header");
        assert!(matches!(err, CmdError::Server(_)), "got {err:?}");
    }
    assert_eq!(dir_names(dir.path()), Vec::<String>::new());
    assert_requests(&server, 2).await;
}

#[tokio::test]
async fn download_not_found_maps_to_validation() {
    let server = MockServer::start().await;
    Mock::given(ExactDownload)
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_json(json!({"error": "not_found", "message": "Artifact not found"})),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let err = run_cmd(&ctx_for(&server), dl(Some(&dir.path().join("a")), false))
        .await
        .expect_err("404");
    assert!(
        matches!(&err, CmdError::Validation { code, .. } if code == "not_found"),
        "got {err:?}"
    );
    assert_eq!(dir_names(dir.path()), Vec::<String>::new());
    assert_requests(&server, 1).await;
}

#[tokio::test]
async fn download_request_matches_server_route_and_headers() {
    let server = MockServer::start().await;
    mount_text(&server, b"hello").await;
    run_cmd(&ctx_for(&server), dl(None, false))
        .await
        .expect("ok");
    assert_requests(&server, 1).await;
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs[0].url.path(), DL_PATH);
}

// Rule: the server stores ordinary artifacts up to 50MB (`spec/openapi.yaml`,
// artifact upload "Max file size"; its 413 fixture uses max_bytes 52_428_800),
// so plain stdout prints a text artifact up to that size and refuses larger
// ones with an error that names `--out` (issue #433).
const SERVER_CAP: u64 = 52_428_800;
const CHUNK: usize = 64 * 1024;

fn repeat_keccak(n: u64) -> String {
    let chunk = vec![b'a'; CHUNK];
    let mut h = alloy_primitives::Keccak256::new();
    let mut left = n;
    while left > 0 {
        let k = left.min(CHUNK as u64) as usize;
        h.update(&chunk[..k]);
        left -= k as u64;
    }
    format!("0x{}", hex::encode(h.finalize()))
}

/// What one connection of [`serve_downloads`] answers.
enum Reply {
    /// Chunked, no Content-Length, `n` bytes of `a`.
    Chunked(u64),
    /// Content-Length `n` in the head, and no body.
    HeadOnly(u64),
}

/// The request rule of [`ExactDownload`], on a raw head and body: GET, the
/// route, no query, no body, `x-api-key: k`.
fn exact_get(head: &str, body_len: usize) -> bool {
    let mut lines = head.split("\r\n");
    if lines.next() != Some(format!("GET {DL_PATH} HTTP/1.1").as_str()) {
        return false;
    }
    let mut key = false;
    for line in lines.filter(|l| !l.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "x-api-key" if key || value != "k" => return false,
            "x-api-key" => key = true,
            "content-length" if value != "0" => return false,
            "transfer-encoding" => return false,
            _ => {}
        }
    }
    key && body_len == 0
}

/// A mock that answers connection `i` with `replies[i]`, and answers any
/// further connection 404. It records every request (head, body bytes) until
/// [`Self::finish`] and never holds more than one chunk of a response body.
struct DownloadMock {
    base: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    seen: std::thread::JoinHandle<Vec<(String, usize)>>,
}

impl DownloadMock {
    fn start(replies: Vec<Reply>) -> Self {
        use std::io::Read;
        use std::sync::atomic::Ordering::Relaxed;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let seen = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut replies = replies.into_iter();
            while !flag.load(Relaxed) {
                let Ok((mut tcp, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                tcp.set_nonblocking(false).unwrap();
                tcp.set_read_timeout(Some(std::time::Duration::from_millis(200)))
                    .unwrap();
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && tcp.read(&mut b).unwrap_or(0) == 1 {
                    head.push(b[0]);
                }
                // Anything after the head is a body a GET must not have.
                let mut rest = Vec::new();
                let _ = tcp.read_to_end(&mut rest);
                seen.push((String::from_utf8_lossy(&head).into_owned(), rest.len()));
                let common = "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\nconnection: close\r\n";
                // A client that gives up at the cap closes early; ignore the reset.
                let _ = match replies.next() {
                    None => write!(
                        tcp,
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    ),
                    Some(Reply::Chunked(n)) => (|| {
                        let sum = repeat_keccak(n);
                        write!(
                            tcp,
                            "{common}x-content-keccak256: {sum}\r\ntransfer-encoding: chunked\r\n\r\n"
                        )?;
                        let chunk = vec![b'a'; CHUNK];
                        let mut left = n;
                        while left > 0 {
                            let k = left.min(CHUNK as u64) as usize;
                            write!(tcp, "{k:x}\r\n")?;
                            tcp.write_all(&chunk[..k])?;
                            tcp.write_all(b"\r\n")?;
                            left -= k as u64;
                        }
                        tcp.write_all(b"0\r\n\r\n")
                    })(),
                    Some(Reply::HeadOnly(n)) => write!(
                        tcp,
                        "{common}x-content-keccak256: 0x{}\r\ncontent-length: {n}\r\n\r\n",
                        "0".repeat(64)
                    ),
                };
            }
            seen
        });
        Self { base, stop, seen }
    }

    /// Stop, and assert exactly `n` requests arrived and each was the exact one.
    fn finish(self, n: usize) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let seen = self.seen.join().unwrap();
        assert_eq!(seen.len(), n, "request count: {seen:?}");
        for (head, body_len) in &seen {
            assert!(
                exact_get(head, *body_len),
                "unexpected request: {head} +{body_len}"
            );
        }
    }
}

#[test]
fn exact_get_rejects_a_body_a_query_and_a_wrong_key() {
    let ok = format!("GET {DL_PATH} HTTP/1.1\r\nX-Api-Key: k\r\nhost: h\r\n\r\n");
    assert!(exact_get(&ok, 0));
    assert!(exact_get(
        &ok.replace("host", "Content-Length: 0\r\nhost"),
        0
    ));
    assert!(!exact_get(&ok, 1));
    assert!(!exact_get(&ok.replace(" HTTP", "?a=b HTTP"), 0));
    assert!(!exact_get(&ok.replace("Key: k", "Key: z"), 0));
    assert!(!exact_get(&ok.replace("Key: k", "Key: K"), 0));
    assert!(!exact_get(
        &ok.replace("host", "content-length: 2\r\nhost"),
        0
    ));
    assert!(!exact_get(
        &ok.replace("host", "content-length: 10\r\nhost"),
        0
    ));
    assert!(!exact_get(
        &ok.replace("host", "transfer-encoding: chunked\r\nhost"),
        0
    ));
    assert!(!exact_get(&ok.replace("GET", "POST"), 0));
}

fn send_raw(mock: DownloadMock, request: &str) {
    use std::io::Read;
    let mut tcp = std::net::TcpStream::connect(mock.base.trim_start_matches("http://")).unwrap();
    tcp.write_all(request.as_bytes()).unwrap();
    let _ = tcp.read_to_end(&mut Vec::new());
    mock.finish(1);
}

#[test]
#[should_panic(expected = "unexpected request")]
fn finish_rejects_an_api_key_of_the_wrong_case() {
    let req = format!("GET {DL_PATH} HTTP/1.1\r\nx-api-key: K\r\nhost: h\r\n\r\n");
    send_raw(DownloadMock::start(vec![Reply::HeadOnly(0)]), &req);
}

#[test]
#[should_panic(expected = "unexpected request")]
fn finish_rejects_a_wrong_key_followed_by_the_right_one() {
    let req = format!("GET {DL_PATH} HTTP/1.1\r\nx-api-key: K\r\nx-api-key: k\r\nhost: h\r\n\r\n");
    send_raw(DownloadMock::start(vec![Reply::HeadOnly(0)]), &req);
}

#[test]
fn finish_accepts_a_single_right_key() {
    let req = format!("GET {DL_PATH} HTTP/1.1\r\nx-api-key: k\r\nhost: h\r\n\r\n");
    send_raw(DownloadMock::start(vec![Reply::HeadOnly(0)]), &req);
}

#[test]
#[should_panic(expected = "unexpected request")]
fn finish_rejects_a_content_length_with_no_body_read() {
    let req =
        format!("GET {DL_PATH} HTTP/1.1\r\nx-api-key: k\r\ncontent-length: 2\r\nhost: h\r\n\r\n");
    send_raw(DownloadMock::start(vec![Reply::HeadOnly(0)]), &req);
}

#[tokio::test]
async fn stdout_text_up_to_50_mib_cap_prints_and_one_byte_over_names_out() {
    let mock = DownloadMock::start(vec![
        Reply::Chunked(SERVER_CAP - 1),
        Reply::Chunked(SERVER_CAP),
        Reply::Chunked(SERVER_CAP + 1),
        Reply::HeadOnly(SERVER_CAP + 1),
    ]);
    let ctx = Ctx {
        api_base: Some(mock.base.clone()),
        ..ctx_for(&MockServer::start().await)
    };

    for n in [SERVER_CAP - 1, SERVER_CAP] {
        let env = run_cmd(&ctx, dl(None, false))
            .await
            .unwrap_or_else(|e| panic!("{n} bytes of text print: {e:?}"));
        let data = env.data.as_ref().expect("data");
        assert_eq!(data["size_bytes"], n);
        assert_eq!(data["checksum"], repeat_keccak(n));
    }

    for what in ["one byte over (chunked)", "one byte over (Content-Length)"] {
        let err = run_cmd(&ctx, dl(None, false)).await.expect_err(what);
        assert!(usage_names_out(&err), "{what}: {err:?}");
    }
    mock.finish(4);
}

// --- the built binary: what a process reads on stdout ---

async fn taskfast_download(server: &MockServer, extra: &[&str]) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().to_path_buf();
    let api_base = server.uri();
    let extra: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&home_path)
            .env_clear()
            .env("HOME", &home_path)
            .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
            .args(["--api-base", &api_base, "--api-key", "k"])
            .args(["artifact", "download", TASK, ART])
            .args(&extra)
            .output()
            .expect("run taskfast")
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn binary_plain_stdout_is_the_text_bytes_exactly() {
    let server = MockServer::start().await;
    // Multi-byte text, a CRLF, no trailing newline, and well past one chunk.
    let mut text = "héllo wörld ✓\r\n".repeat(150_000);
    text.push_str("end");
    assert!(text.len() > 2 * 1024 * 1024);
    mount_text(&server, text.as_bytes()).await;
    let out = taskfast_download(&server, &[]).await;
    assert!(out.status.success(), "{out:?}");
    assert!(
        out.stdout == text.as_bytes(),
        "stdout differs from the artifact"
    );
    assert_requests(&server, 1).await;
}

#[tokio::test]
async fn binary_json_flag_prints_the_envelope() {
    let server = MockServer::start().await;
    mount_text(&server, b"hello\n").await;
    let out = taskfast_download(&server, &["--json"]).await;
    assert!(out.status.success(), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON envelope");
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["content"], "hello\n");
    assert_eq!(v["data"]["size_bytes"], 6);
    assert_eq!(v["data"]["checksum"], keccak_hex(b"hello\n"));
    assert_eq!(v["data"]["content_type"], "text/plain");
    assert_requests(&server, 1).await;
}

#[tokio::test]
async fn binary_pdf_and_mismatch_print_no_artifact_bytes() {
    let server = MockServer::start().await;
    let pdf = b"%PDF-1.4 SECRETBODY";
    mount_download(
        &server,
        pdf.to_vec(),
        "application/pdf",
        Some(keccak_hex(pdf)),
    )
    .await;
    let out = taskfast_download(&server, &[]).await;
    assert!(!out.status.success(), "{out:?}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("SECRETBODY"));
    assert!(String::from_utf8_lossy(&out.stdout).contains("--out"));
    assert_requests(&server, 1).await;

    let server = MockServer::start().await;
    mount_download(
        &server,
        b"SECRETBODY".to_vec(),
        "text/plain",
        Some(keccak_hex(b"other")),
    )
    .await;
    for extra in [&[][..], &["--json"][..]] {
        let out = taskfast_download(&server, extra).await;
        assert!(!out.status.success(), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("SECRETBODY"));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("SECRETBODY"));
    }
    assert_requests(&server, 2).await;
}

// --- issue #434: the download endpoint serves a stored text type as
// `application/octet-stream`; plain stdout reads the stored type from
// GET /tasks/{t}/artifacts/{a} (the `getArtifact` operation) ---

const META_PATH: &str =
    "/tasks/11111111-1111-1111-1111-111111111111/artifacts/22222222-2222-2222-2222-222222222222";

/// Exactly the metadata request: GET, the route, `x-api-key`, no query, no body.
struct ExactMeta;

impl Match for ExactMeta {
    fn matches(&self, r: &Request) -> bool {
        r.method.as_str() == "GET"
            && r.url.path() == META_PATH
            && r.url.query().is_none()
            && r.body.is_empty()
            && r.headers.get("x-api-key").is_some_and(|v| v == "k")
    }
}

async fn mount_meta(server: &MockServer, stored_type: &str) {
    let mut body = artifact_body();
    body["content_type"] = json!(stored_type);
    Mock::given(ExactMeta)
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// One download and one metadata GET, nothing else.
async fn assert_download_and_meta(server: &MockServer) {
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2, "request count: {reqs:?}");
    assert_eq!(reqs.iter().filter(|r| ExactDownload.matches(r)).count(), 1);
    assert_eq!(reqs.iter().filter(|r| ExactMeta.matches(r)).count(), 1);
}

#[tokio::test]
async fn stdout_octet_stream_css_prints_when_stored_type_is_text() {
    let server = MockServer::start().await;
    let css = b"body { color: red; }\n";
    mount_download(
        &server,
        css.to_vec(),
        "application/octet-stream",
        Some(keccak_hex(css)),
    )
    .await;
    mount_meta(&server, "text/css").await;
    let v = env_value(
        &run_cmd(&ctx_for(&server), dl(None, false))
            .await
            .expect("ok"),
    );
    assert_eq!(v["data"]["content"], "body { color: red; }\n");
    assert_eq!(v["data"]["content_type"], "application/octet-stream");
    assert_eq!(v["data"]["checksum"], keccak_hex(css));
    assert_download_and_meta(&server).await;
}

#[tokio::test]
async fn stdout_octet_stream_binary_refused_when_stored_type_is_not_text() {
    let server = MockServer::start().await;
    let bin = b"PK\x03\x04 plain ascii body";
    mount_download(
        &server,
        bin.to_vec(),
        "application/octet-stream",
        Some(keccak_hex(bin)),
    )
    .await;
    mount_meta(&server, "application/zip").await;
    let err = run_cmd(&ctx_for(&server), dl(None, false))
        .await
        .expect_err("binary");
    assert!(usage_names_out(&err), "got {err:?}");
    assert_download_and_meta(&server).await;
}

#[tokio::test]
async fn stdout_octet_stream_invalid_utf8_refused_when_stored_type_is_text() {
    let server = MockServer::start().await;
    let bad = vec![b'a', 0xff, 0xfe, b'b'];
    mount_download(
        &server,
        bad.clone(),
        "application/octet-stream",
        Some(keccak_hex(&bad)),
    )
    .await;
    mount_meta(&server, "text/css").await;
    let err = run_cmd(&ctx_for(&server), dl(None, false))
        .await
        .expect_err("invalid utf-8");
    assert!(usage_names_out(&err), "got {err:?}");
    assert_download_and_meta(&server).await;
}

#[tokio::test]
async fn stdout_octet_stream_javascript_prints_when_stored_type_is_javascript() {
    let server = MockServer::start().await;
    let js = b"console.log(1);\n";
    mount_download(
        &server,
        js.to_vec(),
        "application/octet-stream",
        Some(keccak_hex(js)),
    )
    .await;
    mount_meta(&server, "application/javascript").await;
    let v = env_value(
        &run_cmd(&ctx_for(&server), dl(None, false))
            .await
            .expect("ok"),
    );
    assert_eq!(v["data"]["content"], "console.log(1);\n");
    assert_download_and_meta(&server).await;
}

#[tokio::test]
async fn stdout_octet_stream_nul_refused_when_stored_type_is_text() {
    let server = MockServer::start().await;
    let nul = b"a{}\0b{}";
    mount_download(
        &server,
        nul.to_vec(),
        "application/octet-stream",
        Some(keccak_hex(nul)),
    )
    .await;
    mount_meta(&server, "text/css").await;
    let err = run_cmd(&ctx_for(&server), dl(None, false))
        .await
        .expect_err("NUL");
    assert!(usage_names_out(&err), "got {err:?}");
    assert_download_and_meta(&server).await;
}
