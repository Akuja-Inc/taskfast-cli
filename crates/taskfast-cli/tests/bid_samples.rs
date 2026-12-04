// SPDX-License-Identifier: MIT
//! Wiremock tests for `taskfast bid create --portfolio/--sample/--sample-id`
//! and `taskfast bid sample download` (gh#3120).

use std::path::{Path, PathBuf};

use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::bid::{run, Command, CreateArgs, SampleCommand, SampleDownloadArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::{Envelope, Environment};

const TASK: &str = "00000000-0000-0000-0000-0000000000aa";
const BID: &str = "00000000-0000-0000-0000-00000000b1d1";
const SAMPLE_A: &str = "00000000-0000-0000-0000-0000000005a1";
const SAMPLE_B: &str = "00000000-0000-0000-0000-0000000005a2";
const UPLOAD_A: &str = "00000000-0000-0000-0000-0000000000f1";
const UPLOAD_B: &str = "00000000-0000-0000-0000-0000000000f2";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nbody";

fn ctx_for(server: &MockServer) -> Ctx {
    Ctx {
        api_key: Some("k".into()),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: PathBuf::from("/dev/null"),
        dry_run: false,
        quiet: true,
        allow_custom_endpoints: true,
        ..Default::default()
    }
}

fn staging(server: &MockServer) -> Ctx {
    Ctx {
        environment: Environment::Staging,
        ..ctx_for(server)
    }
}

fn value(e: &Envelope) -> serde_json::Value {
    serde_json::to_value(e).unwrap()
}

fn create_args(portfolio: Option<&str>, samples: &[&Path], ids: &[&str]) -> CreateArgs {
    CreateArgs {
        task_id: TASK.into(),
        price: "75.00".into(),
        pitch: None,
        portfolio: portfolio.map(Into::into),
        sample: samples.iter().map(|p| p.to_path_buf()).collect(),
        sample_id: ids.iter().map(|s| (*s).into()).collect(),
    }
}

fn file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn bid_body() -> serde_json::Value {
    json!({
        "id": BID, "task_id": TASK,
        "agent_id": "00000000-0000-0000-0000-0000000000a0",
        "price": "75.00", "status": "pending",
        "created_at": "2026-01-01T00:00:00Z",
    })
}

fn sample_body(id: &str, name: &str) -> serde_json::Value {
    json!({
        "id": id, "task_id": TASK, "bid_id": null, "filename": name,
        "content_type": "image/png", "size_bytes": PNG.len(),
        "content_hash": format!("0x{}", "0".repeat(64)),
        "created_at": "2026-01-01T00:00:00Z",
        "download_url": format!("/api/bid_samples/{id}/download"),
    })
}

fn ticket(upload: &str, url: String) -> serde_json::Value {
    json!({
        "upload_id": upload, "method": "put", "url": url,
        "headers": {"content-type": "image/png"},
        "expires_at": (jiff::Timestamp::now() + jiff::SignedDuration::from_mins(15)).to_string(),
    })
}

async fn mount_sample_flow(server: &MockServer, upload: &str, sample: &str, name: &str) {
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
        .and(body_partial_json(json!({ "filename": name })))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(ticket(upload, format!("{}/put/{upload}", server.uri()))),
        )
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/put/{upload}")))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/tasks/{TASK}/bid_samples/uploads/{upload}/complete"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(sample_body(sample, name)))
        .expect(1)
        .mount(server)
        .await;
}

async fn mount_no_requests(server: &MockServer) {
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(server)
        .await;
}

#[tokio::test]
async fn portfolio_only_creates_without_uploads() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .and(body_partial_json(
            json!({ "price": "75.00", "portfolio_url": "https://example.com/me" }),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(bid_body()))
        .expect(1)
        .mount(&server)
        .await;
    let v = value(
        &run(
            &ctx_for(&server),
            Command::Create(create_args(Some("https://example.com/me"), &[], &[])),
        )
        .await
        .expect("create ok"),
    );
    assert_eq!(v["data"]["bid"]["id"], BID);
}

#[tokio::test]
async fn two_samples_upload_then_create_names_both_in_order() {
    let server = MockServer::start().await;
    mount_sample_flow(&server, UPLOAD_A, SAMPLE_A, "a.png").await;
    mount_sample_flow(&server, UPLOAD_B, SAMPLE_B, "b.png").await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .and(body_partial_json(
            json!({ "sample_ids": [SAMPLE_A, SAMPLE_B] }),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(bid_body()))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (
        file(dir.path(), "a.png", PNG),
        file(dir.path(), "b.png", PNG),
    );
    let v = value(
        &run(
            &staging(&server),
            Command::Create(create_args(None, &[&a, &b], &[])),
        )
        .await
        .expect("create ok"),
    );
    assert_eq!(v["data"]["bid"]["id"], BID);
}

#[tokio::test]
async fn non_r2_upload_url_is_refused_before_the_put() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(ticket(UPLOAD_A, format!("{}/put/x", server.uri()))),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let ctx = Ctx {
        allow_custom_endpoints: false,
        ..staging(&server)
    };
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let err = run(&ctx, Command::Create(create_args(None, &[&a], &[])))
        .await
        .expect_err("non-R2 host");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn too_many_samples_or_a_bad_file_fail_before_any_request() {
    let server = MockServer::start().await;
    mount_no_requests(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let png = file(dir.path(), "a.png", PNG);
    let svg = file(dir.path(), "a.svg", b"<svg/>");
    let big = file(dir.path(), "big.png", &vec![0u8; 5 * 1024 * 1024 + 1]);
    let ids = [SAMPLE_A, SAMPLE_B];
    for args in [
        create_args(None, &[&png, &png, &png, &png], &[]),
        create_args(None, &[&png, &png], &ids),
        create_args(None, &[&svg], &[]),
        create_args(None, &[&big], &[]),
        create_args(None, &[&dir.path().join("missing.png")], &[]),
    ] {
        let err = run(&ctx_for(&server), Command::Create(args))
            .await
            .expect_err("refused locally");
        assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
    }
}

#[tokio::test]
async fn initiate_413_and_415_map_to_validation() {
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    for (status, code) in [(413, "file_too_large"), (415, "unsupported_media_type")] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_json(json!({ "error": code, "message": "nope" })),
            )
            .mount(&server)
            .await;
        let err = run(
            &ctx_for(&server),
            Command::Create(create_args(None, &[&a], &[])),
        )
        .await
        .expect_err("refused");
        assert!(
            matches!(&err, CmdError::Validation { code: c, .. } if c == code),
            "{status}: got {err:?}"
        );
    }
}

#[tokio::test]
async fn create_failure_after_uploads_lists_the_sample_ids() {
    let server = MockServer::start().await;
    mount_sample_flow(&server, UPLOAD_A, SAMPLE_A, "a.png").await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .respond_with(
            ResponseTemplate::new(409).set_body_json(
                json!({ "error": "task_not_biddable", "message": "task is closed" }),
            ),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let err = run(
        &ctx_for(&server),
        Command::Create(create_args(None, &[&a], &[])),
    )
    .await
    .expect_err("create refused");
    let msg = err.to_string();
    assert!(msg.contains("task is closed"), "{msg}");
    assert!(msg.contains(SAMPLE_A), "{msg}");
    assert!(msg.contains("--sample-id"), "{msg}");
}

#[tokio::test]
async fn sample_id_passes_straight_through() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .and(body_partial_json(json!({ "sample_ids": [SAMPLE_A] })))
        .respond_with(ResponseTemplate::new(201).set_body_json(bid_body()))
        .expect(1)
        .mount(&server)
        .await;
    run(
        &ctx_for(&server),
        Command::Create(create_args(None, &[], &[SAMPLE_A])),
    )
    .await
    .expect("create ok");
}

#[tokio::test]
async fn direct_upload_unavailable_fails_cleanly_even_on_local() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_json(json!({ "error": "direct_upload_unavailable", "message": "no R2" })),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .respond_with(ResponseTemplate::new(201).set_body_json(bid_body()))
        .expect(0)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let err = run(
        &ctx_for(&server),
        Command::Create(create_args(None, &[&a], &[])),
    )
    .await
    .expect_err("503");
    assert!(err.to_string().contains("no R2"), "{err}");
}

#[tokio::test]
async fn dry_run_describes_the_samples_and_sends_nothing() {
    let server = MockServer::start().await;
    mount_no_requests(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let ctx = Ctx {
        dry_run: true,
        ..ctx_for(&server)
    };
    let v = value(
        &run(
            &ctx,
            Command::Create(create_args(
                Some("https://example.com/me"),
                &[&a],
                &[SAMPLE_B],
            )),
        )
        .await
        .expect("dry run"),
    );
    assert_eq!(v["data"]["action"], "would_create_bid");
    assert_eq!(v["data"]["portfolio_url"], "https://example.com/me");
    assert_eq!(v["data"]["samples"][0]["filename"], "a.png");
    assert_eq!(v["data"]["samples"][0]["content_type"], "image/png");
    assert_eq!(v["data"]["samples"][0]["size_bytes"], PNG.len());
    assert_eq!(v["data"]["sample_ids"][0], SAMPLE_B);
}

fn download(out: &Path, force: bool) -> Command {
    Command::Sample(SampleCommand::Download(SampleDownloadArgs {
        sample_id: SAMPLE_A.into(),
        out: Some(out.to_path_buf()),
        force,
    }))
}

async fn mount_download(server: &MockServer, bytes: &[u8]) {
    Mock::given(method("GET"))
        .and(path(format!("/bid_samples/{SAMPLE_A}/download")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .insert_header("content-disposition", "attachment; filename=\"logo.png\"")
                .set_body_bytes(bytes.to_vec()),
        )
        .mount(server)
        .await;
}

#[tokio::test]
async fn download_writes_exact_bytes_and_refuses_to_clobber() {
    let server = MockServer::start().await;
    mount_download(&server, PNG).await;
    let dir = tempfile::tempdir().unwrap();
    let v = value(
        &run(&ctx_for(&server), download(dir.path(), false))
            .await
            .expect("download ok"),
    );
    let dest = dir.path().join("logo.png");
    assert_eq!(v["data"]["path"], dest.display().to_string());
    assert_eq!(v["data"]["size_bytes"], PNG.len());
    assert_eq!(std::fs::read(&dest).unwrap(), PNG);

    let err = run(&ctx_for(&server), download(dir.path(), false))
        .await
        .expect_err("clobber refused");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
    assert_eq!(std::fs::read(&dest).unwrap(), PNG);

    run(&ctx_for(&server), download(dir.path(), true))
        .await
        .expect("--force replaces");
    let mut left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["logo.png"]);
}
