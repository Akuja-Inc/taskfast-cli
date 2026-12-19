// SPDX-License-Identifier: MIT
//! Wiremock tests for `taskfast artifact`.

use std::io::Write;

use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

// --- `artifact download` (taskfast PR #3379: GET /tasks/{t}/artifacts/{a}/download,
// keccak-256 of the bytes in the `x-content-keccak256` response header) ---

fn keccak_hex(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(alloy_primitives::keccak256(bytes)))
}

async fn mount_download(server: &MockServer, body: Vec<u8>, hash: Option<String>) {
    let mut resp = ResponseTemplate::new(200)
        .insert_header("content-type", "text/plain")
        .insert_header("content-disposition", "attachment; filename=\"report.txt\"")
        .set_body_bytes(body);
    if let Some(h) = hash {
        resp = resp.insert_header("x-content-keccak256", h.as_str());
    }
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/artifacts/{ART}/download")))
        .and(header("x-api-key", "k"))
        .respond_with(resp)
        .mount(server)
        .await;
}

fn dl(out: Option<&std::path::Path>, force: bool) -> ArtifactCommand {
    ArtifactCommand::Download(DownloadArgs {
        task_id: TASK.into(),
        artifact_id: ART.into(),
        out: out.map(Into::into),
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

#[tokio::test]
async fn artifact_download_checksum_mismatch_fails_and_writes_nothing() {
    let server = MockServer::start().await;
    mount_download(&server, b"hello".to_vec(), Some(keccak_hex(b"other"))).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out.txt");
    let err = run_cmd(&ctx_for(&server), dl(Some(&dest), false))
        .await
        .expect_err("mismatch");
    assert!(matches!(err, CmdError::Server(_)), "got {err:?}");
    assert!(dir_names(dir.path()).is_empty(), "no file, no .part");

    std::fs::write(&dest, b"keep").unwrap();
    let err = run_cmd(&ctx_for(&server), dl(Some(&dest), true))
        .await
        .expect_err("mismatch under --force");
    assert!(matches!(err, CmdError::Server(_)), "got {err:?}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"keep");
    assert_eq!(dir_names(dir.path()), ["out.txt"]);
}

#[tokio::test]
async fn stdout_text_artifact_returns_content_in_envelope() {
    let server = MockServer::start().await;
    mount_download(&server, b"hello".to_vec(), Some(keccak_hex(b"hello"))).await;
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
}

#[tokio::test]
async fn stdout_binary_artifact_refused_without_out() {
    let server = MockServer::start().await;
    let bin = vec![0x89, b'P', 0, 0xff, 0xfe];
    mount_download(&server, bin.clone(), Some(keccak_hex(&bin))).await;
    let err = run_cmd(&ctx_for(&server), dl(None, false))
        .await
        .expect_err("binary");
    assert!(
        matches!(&err, CmdError::Usage(m) if m.contains("--out")),
        "got {err:?}"
    );
}

#[tokio::test]
async fn outfile_writes_verified_bytes() {
    let server = MockServer::start().await;
    let bin = vec![0x89, b'P', 0, 0xff, 0xfe];
    mount_download(&server, bin.clone(), Some(keccak_hex(&bin))).await;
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
    assert_eq!(v["data"]["content_type"], "text/plain");
    assert!(v["data"]["content"].is_null());

    // An existing directory gets the server's filename.
    run_cmd(&ctx_for(&server), dl(Some(dir.path()), false))
        .await
        .expect("dir ok");
    assert_eq!(dir_names(dir.path()), ["a.bin", "report.txt"]);
}

#[tokio::test]
async fn outfile_existing_file_refused_then_force_replaces() {
    let server = MockServer::start().await;
    mount_download(&server, b"new".to_vec(), Some(keccak_hex(b"new"))).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.txt");
    std::fs::write(&dest, b"old").unwrap();
    let err = run_cmd(&ctx_for(&server), dl(Some(&dest), false))
        .await
        .expect_err("refused");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"old");
    assert!(server.received_requests().await.unwrap().is_empty());

    run_cmd(&ctx_for(&server), dl(Some(&dest), true))
        .await
        .expect("force");
    assert_eq!(std::fs::read(&dest).unwrap(), b"new");
}

#[cfg(unix)]
#[tokio::test]
async fn outfile_symlink_is_not_followed() {
    let server = MockServer::start().await;
    mount_download(&server, b"new".to_vec(), Some(keccak_hex(b"new"))).await;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    std::fs::write(&target, b"secret").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let err = run_cmd(&ctx_for(&server), dl(Some(&link), false))
        .await
        .expect_err("refused");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
    assert_eq!(std::fs::read(&target).unwrap(), b"secret");

    run_cmd(&ctx_for(&server), dl(Some(&link), true))
        .await
        .expect("force");
    assert_eq!(std::fs::read(&target).unwrap(), b"secret");
    assert!(!std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(std::fs::read(&link).unwrap(), b"new");
}

#[tokio::test]
async fn missing_checksum_header_fails_and_writes_nothing() {
    let server = MockServer::start().await;
    mount_download(&server, b"hello".to_vec(), None).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a.txt");
    for out in [Some(dest.as_path()), None] {
        let err = run_cmd(&ctx_for(&server), dl(out, false))
            .await
            .expect_err("no header");
        assert!(matches!(err, CmdError::Server(_)), "got {err:?}");
    }
    assert_eq!(dir_names(dir.path()), Vec::<String>::new());
}

#[tokio::test]
async fn download_not_found_maps_to_validation() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/artifacts/{ART}/download")))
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
}

#[tokio::test]
async fn download_request_matches_server_route_and_headers() {
    let server = MockServer::start().await;
    mount_download(&server, b"hello".to_vec(), Some(keccak_hex(b"hello"))).await;
    run_cmd(&ctx_for(&server), dl(None, false))
        .await
        .expect("ok");
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method.as_str(), "GET");
    assert_eq!(
        reqs[0].url.path(),
        format!("/tasks/{TASK}/artifacts/{ART}/download")
    );
    assert_eq!(reqs[0].headers.get("x-api-key").unwrap(), "k");
}

#[tokio::test]
async fn stdout_over_cap_refused_without_out() {
    let server = MockServer::start().await;
    let big = vec![b'a'; 16 * 1024 * 1024 + 1];
    mount_download(&server, big.clone(), Some(keccak_hex(&big))).await;
    let err = run_cmd(&ctx_for(&server), dl(None, false))
        .await
        .expect_err("over cap");
    assert!(
        matches!(&err, CmdError::Usage(m) if m.contains("--out")),
        "got {err:?}"
    );
}
