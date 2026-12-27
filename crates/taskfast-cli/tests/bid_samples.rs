// SPDX-License-Identifier: MIT
//! Wiremock tests for `taskfast bid create --portfolio/--sample/--sample-id`
//! and `taskfast bid sample download` (gh#3120).

use std::path::{Path, PathBuf};

use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::bid::CreateArgs;
use taskfast_cli::cmd::bid_samples::{
    run, BidCommand, CreateWithSamplesArgs, SampleCommand, SampleDownloadArgs,
};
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

fn create_args(portfolio: Option<&str>, samples: &[&Path], ids: &[&str]) -> CreateWithSamplesArgs {
    CreateWithSamplesArgs {
        base: CreateArgs {
            task_id: TASK.into(),
            price: "75.00".into(),
            pitch: None,
        },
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
            BidCommand::Create(create_args(Some("https://example.com/me"), &[], &[])),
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
            json!({ "pitch": "why me", "sample_ids": [SAMPLE_A, SAMPLE_B] }),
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
    let mut args = create_args(None, &[&a, &b], &[]);
    args.base.pitch = Some("why me".into());
    let v = value(
        &run(&staging(&server), BidCommand::Create(args))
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
    let err = run(&ctx, BidCommand::Create(create_args(None, &[&a], &[])))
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
    let empty = file(dir.path(), "empty.png", b"");
    let big = file(dir.path(), "big.png", &vec![0u8; 5 * 1024 * 1024 + 1]);
    let ids = [SAMPLE_A, SAMPLE_B];
    for args in [
        create_args(None, &[&png, &png, &png, &png], &[]),
        create_args(None, &[&png, &png], &ids),
        create_args(None, &[&svg], &[]),
        create_args(None, &[&big], &[]),
        create_args(None, &[&png, &empty], &[]),
        create_args(None, &[&png], &[SAMPLE_A, SAMPLE_A]),
        create_args(None, &[&dir.path().join("missing.png")], &[]),
    ] {
        let err = run(&ctx_for(&server), BidCommand::Create(args))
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
            BidCommand::Create(create_args(None, &[&a], &[])),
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
        BidCommand::Create(create_args(None, &[&a], &[])),
    )
    .await
    .expect_err("create refused");
    let msg = err.to_string();
    assert!(msg.contains("task is closed"), "{msg}");
    assert!(msg.contains(SAMPLE_A), "{msg}");
    assert!(msg.contains("--sample-id"), "{msg}");
    assert!(!msg.contains("bid list"), "{msg}");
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
        BidCommand::Create(create_args(None, &[], &[SAMPLE_A])),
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
        BidCommand::Create(create_args(None, &[&a], &[])),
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
            BidCommand::Create(create_args(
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

fn download(out: &Path, force: bool) -> BidCommand {
    BidCommand::Sample(SampleCommand::Download(SampleDownloadArgs {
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

fn ticket_expiring(upload: &str, url: String, expires: jiff::Timestamp) -> serde_json::Value {
    json!({
        "upload_id": upload, "method": "put", "url": url,
        "headers": {"content-type": "image/png"},
        "expires_at": expires.to_string(),
    })
}

#[tokio::test]
async fn dry_run_download_with_force_leaves_an_existing_file_alone() {
    let server = MockServer::start().await;
    mount_download(&server, PNG).await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("logo.png");
    std::fs::write(&dest, b"keep me").unwrap();
    let ctx = Ctx {
        dry_run: true,
        ..ctx_for(&server)
    };
    let v = value(
        &run(&ctx, download(dir.path(), true))
            .await
            .expect("dry run ok"),
    );
    assert_eq!(v["data"]["action"], "would_download_bid_sample");
    assert_eq!(v["data"]["path"], dest.display().to_string());
    assert_eq!(std::fs::read(&dest).unwrap(), b"keep me");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn a_failed_later_upload_keeps_the_completed_sample_id() {
    let server = MockServer::start().await;
    mount_sample_flow(&server, UPLOAD_A, SAMPLE_A, "a.png").await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
        .and(body_partial_json(json!({ "filename": "b.png" })))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(ticket(UPLOAD_B, "http://127.0.0.1:1/put".into())),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (
        file(dir.path(), "a.png", PNG),
        file(dir.path(), "b.png", PNG),
    );
    let err = run(
        &ctx_for(&server),
        BidCommand::Create(create_args(None, &[&a, &b], &[])),
    )
    .await
    .expect_err("second PUT cannot connect");
    assert_eq!(err.code(), "network");
    assert_eq!(err.unlinked_samples().len(), 1);
    let msg = err.to_string();
    assert!(msg.contains(&format!("--sample-id {SAMPLE_A}")), "{msg}");
}

#[tokio::test]
async fn a_404_on_initiate_is_not_found_not_missing_upload_support() {
    for env in [Environment::Local, Environment::Staging] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(json!({ "error": "not_found", "message": "no such task" })),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let a = file(dir.path(), "a.png", PNG);
        let ctx = Ctx {
            environment: env,
            ..ctx_for(&server)
        };
        let err = run(&ctx, BidCommand::Create(create_args(None, &[&a], &[])))
            .await
            .expect_err("404");
        let msg = err.to_string();
        assert!(msg.contains("no such task"), "{env:?}: {msg}");
        assert!(!msg.contains("direct uploads"), "{env:?}: {msg}");
    }
}

#[tokio::test]
async fn complete_retries_a_503_past_the_link_expiry() {
    let server = MockServer::start().await;
    let expired = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(1);
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
        .respond_with(ResponseTemplate::new(201).set_body_json(ticket_expiring(
            UPLOAD_A,
            format!("{}/put/{UPLOAD_A}", server.uri()),
            expired,
        )))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let complete = format!("/tasks/{TASK}/bid_samples/uploads/{UPLOAD_A}/complete");
    Mock::given(method("POST"))
        .and(path(complete.clone()))
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_json(json!({ "error": "ingest_unavailable", "message": "try again" })),
        )
        .up_to_n_times(3)
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(complete))
        .respond_with(ResponseTemplate::new(201).set_body_json(sample_body(SAMPLE_A, "a.png")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .and(body_partial_json(json!({ "sample_ids": [SAMPLE_A] })))
        .respond_with(ResponseTemplate::new(201).set_body_json(bid_body()))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    run(
        &ctx_for(&server),
        BidCommand::Create(create_args(None, &[&a], &[])),
    )
    .await
    .expect("complete retried past expiry");
}

#[tokio::test]
async fn complete_stops_on_upload_expired() {
    let server = MockServer::start().await;
    let expired = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(1);
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
        .respond_with(ResponseTemplate::new(201).set_body_json(ticket_expiring(
            UPLOAD_A,
            format!("{}/put/{UPLOAD_A}", server.uri()),
            expired,
        )))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/tasks/{TASK}/bid_samples/uploads/{UPLOAD_A}/complete"
        )))
        .respond_with(
            ResponseTemplate::new(409)
                .set_body_json(json!({ "error": "upload_expired", "message": "upload expired" })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let err = run(
        &ctx_for(&server),
        BidCommand::Create(create_args(None, &[&a], &[])),
    )
    .await
    .expect_err("expired");
    assert!(err.to_string().contains("upload expired"), "{err}");
}

#[tokio::test]
async fn a_stalled_put_fails_at_the_ticket_expiry() {
    let server = MockServer::start().await;
    let expires = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(1);
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
        .respond_with(ResponseTemplate::new(201).set_body_json(ticket_expiring(
            UPLOAD_A,
            format!("{}/put/{UPLOAD_A}", server.uri()),
            expires,
        )))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(8)))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let started = std::time::Instant::now();
    let err = run(
        &ctx_for(&server),
        BidCommand::Create(create_args(None, &[&a], &[])),
    )
    .await
    .expect_err("stalled PUT");
    assert!(matches!(err, CmdError::Network(_)), "got {err:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(6));
}

#[tokio::test]
async fn an_out_of_range_ticket_expiry_is_an_error_not_a_panic() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "upload_id": UPLOAD_A, "method": "put",
            "url": format!("{}/put/{UPLOAD_A}", server.uri()),
            "headers": {"content-type": "image/png"},
            "expires_at": "9999-12-30T22:00:00Z",
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let err = run(
        &ctx_for(&server),
        BidCommand::Create(create_args(None, &[&a], &[])),
    )
    .await
    .expect_err("bad ticket");
    assert!(matches!(err, CmdError::Server(_)), "got {err:?}");
}

#[tokio::test]
async fn a_429_after_uploads_carries_the_sample_ids_in_the_json_error() {
    let server = MockServer::start().await;
    mount_sample_flow(&server, UPLOAD_A, SAMPLE_A, "a.png").await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "30")
                .set_body_json(json!({ "error": "rate_limited", "message": "slow down" })),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let ctx = ctx_for(&server);
    let err = run(&ctx, BidCommand::Create(create_args(None, &[&a], &[])))
        .await
        .expect_err("429");
    let v = Envelope::error(ctx.environment, false, &err).error_json(&err);
    assert_eq!(v["error"]["code"], "rate_limited");
    assert_eq!(v["error"]["retry_after_seconds"], 30);
    assert_eq!(v["error"]["sample_ids"], json!([SAMPLE_A]));
    assert!(v["error"].get("partial").is_none());
    assert_eq!(err.exit_code(), taskfast_cli::exit::ExitCode::RateLimited);
}

#[tokio::test]
async fn a_daily_limit_after_uploads_keeps_the_sentence_the_wait_and_the_sample_ids() {
    const LIMIT: &str = "Daily bid placement limit reached. It resets at 00:00 UTC.";
    let server = MockServer::start().await;
    mount_sample_flow(&server, UPLOAD_A, SAMPLE_A, "a.png").await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "41234")
                .set_body_json(json!({
                    "error": "velocity_limit",
                    "message": LIMIT,
                    "retry_after_seconds": 41234,
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let ctx = ctx_for(&server);
    let err = run(&ctx, BidCommand::Create(create_args(None, &[&a], &[])))
        .await
        .expect_err("daily limit");
    let v = Envelope::error(ctx.environment, false, &err).error_json(&err);
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.starts_with(LIMIT), "{message}");
    assert!(
        message.contains(&format!("--sample-id {SAMPLE_A}")),
        "{message}"
    );
    assert!(!message.contains("the bid may already exist"), "{message}");
    assert_eq!(v["error"]["sample_ids"], json!([SAMPLE_A]));
    assert_eq!(v["error"]["retry_after_seconds"], 41234);
}

#[tokio::test]
async fn an_uncertain_create_failure_says_to_check_bid_list_first() {
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let server = MockServer::start().await;
    mount_sample_flow(&server, UPLOAD_A, SAMPLE_A, "a.png").await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_json(json!({ "error": "unavailable", "message": "try later" })),
        )
        .mount(&server)
        .await;
    let err = run(
        &ctx_for(&server),
        BidCommand::Create(create_args(None, &[&a], &[])),
    )
    .await
    .expect_err("5xx");
    let msg = err.to_string();
    assert!(msg.contains("bid list"), "{msg}");
    assert!(msg.contains("may already exist"), "{msg}");
    assert!(!msg.contains("stay unlinked"), "{msg}");
    assert_eq!(err.unlinked_samples().len(), 1);

    let server = MockServer::start().await;
    mount_sample_flow(&server, UPLOAD_A, SAMPLE_A, "a.png").await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .mount(&server)
        .await;
    let err = run(
        &ctx_for(&server),
        BidCommand::Create(create_args(None, &[&a], &[])),
    )
    .await
    .expect_err("unreadable answer");
    assert!(err.to_string().contains("bid list"), "{err}");
}

#[tokio::test]
async fn a_failed_upload_before_any_bid_still_gets_direct_retry_advice() {
    let server = MockServer::start().await;
    mount_sample_flow(&server, UPLOAD_A, SAMPLE_A, "a.png").await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bid_samples/uploads")))
        .and(body_partial_json(json!({ "filename": "b.png" })))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (
        file(dir.path(), "a.png", PNG),
        file(dir.path(), "b.png", PNG),
    );
    let err = run(
        &ctx_for(&server),
        BidCommand::Create(create_args(None, &[&a, &b], &[])),
    )
    .await
    .expect_err("second initiate fails");
    let msg = err.to_string();
    assert!(msg.contains(&format!("--sample-id {SAMPLE_A}")), "{msg}");
    assert!(!msg.contains("bid list"), "{msg}");
}

#[tokio::test]
async fn dry_run_refuses_a_portfolio_link_the_real_command_would_refuse() {
    let server = MockServer::start().await;
    mount_no_requests(&server).await;
    let ctx = Ctx {
        dry_run: true,
        ..ctx_for(&server)
    };
    let long = format!("https://example.com/{}", "a".repeat(2048));
    let err = run(&ctx, BidCommand::Create(create_args(Some(&long), &[], &[])))
        .await
        .expect_err("too long");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn concurrent_downloads_and_a_long_display_name_do_not_collide() {
    let server = MockServer::start().await;
    let long = format!("{}.png", "n".repeat(220));
    assert_eq!(long.len(), 224);
    Mock::given(method("GET"))
        .and(path(format!("/bid_samples/{SAMPLE_A}/download")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(300))
                .insert_header("content-type", "image/png")
                .insert_header(
                    "content-disposition",
                    format!("attachment; filename=\"{long}\""),
                )
                .set_body_bytes(PNG.to_vec()),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let (one, two) = (
        dir.path().join("review.png"),
        dir.path().join("archive.png"),
    );
    let ctx = ctx_for(&server);
    let (r1, r2) = tokio::join!(
        run(&ctx, download(&one, false)),
        run(&ctx, download(&two, false))
    );
    r1.expect("first download");
    r2.expect("second download");
    assert_eq!(std::fs::read(&one).unwrap(), PNG);
    assert_eq!(std::fs::read(&two).unwrap(), PNG);

    let into_dir = tempfile::tempdir().unwrap();
    run(&ctx, download(into_dir.path(), false))
        .await
        .expect("224-byte name into a directory");
    assert_eq!(std::fs::read(into_dir.path().join(&long)).unwrap(), PNG);
    assert_eq!(std::fs::read_dir(into_dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn retry_advice_offers_only_the_newly_uploaded_ids() {
    let server = MockServer::start().await;
    mount_sample_flow(&server, UPLOAD_A, SAMPLE_A, "a.png").await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK}/bids")))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "bad_request",
            "message": format!("sample {SAMPLE_B} is not an unlinked sample of yours on this task"),
        })))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    let ctx = ctx_for(&server);
    let err = run(
        &ctx,
        BidCommand::Create(create_args(None, &[&a], &[SAMPLE_B])),
    )
    .await
    .expect_err("expired sample id refused");
    let msg = err.to_string();
    assert!(
        msg.contains(&format!("sample {SAMPLE_B} is not an unlinked")),
        "{msg}"
    );
    assert!(msg.contains(&format!("--sample-id {SAMPLE_A}")), "{msg}");
    assert!(!msg.contains(&format!("--sample-id {SAMPLE_B}")), "{msg}");
    let v = Envelope::error(ctx.environment, false, &err).error_json(&err);
    assert_eq!(v["error"]["sample_ids"], json!([SAMPLE_A]));
}

#[tokio::test]
async fn a_non_https_portfolio_is_refused_before_any_upload_and_in_dry_run() {
    let server = MockServer::start().await;
    mount_no_requests(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let a = file(dir.path(), "a.png", PNG);
    for dry_run in [true, false] {
        let ctx = Ctx {
            dry_run,
            ..ctx_for(&server)
        };
        let err = run(
            &ctx,
            BidCommand::Create(create_args(Some("http://example.com/work"), &[&a], &[])),
        )
        .await
        .expect_err("http refused");
        assert!(
            matches!(err, CmdError::Usage(_)),
            "dry_run={dry_run}: {err:?}"
        );
    }
}

async fn download_named(disposition: &str) -> (tempfile::TempDir, serde_json::Value) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/bid_samples/{SAMPLE_A}/download")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .insert_header(
                    "content-disposition",
                    reqwest::header::HeaderValue::from_bytes(disposition.as_bytes()).unwrap(),
                )
                .set_body_bytes(PNG.to_vec()),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let v = value(
        &run(&ctx_for(&server), download(dir.path(), false))
            .await
            .expect("download ok"),
    );
    (dir, v)
}

#[tokio::test]
async fn utf8_download_names_are_kept() {
    let (dir, _) = download_named("attachment; filename=\"café.png\"").await;
    assert_eq!(std::fs::read(dir.path().join("café.png")).unwrap(), PNG);
    let (dir, _) =
        download_named("attachment; filename=\"cafe.png\"; filename*=UTF-8''%63af%C3%A9.png").await;
    assert_eq!(std::fs::read(dir.path().join("café.png")).unwrap(), PNG);
}

#[tokio::test]
async fn temp_names_do_not_depend_on_the_process_id_and_a_counter() {
    let server = MockServer::start().await;
    mount_download(&server, PNG).await;
    let dir = tempfile::tempdir().unwrap();
    let pid = std::process::id();
    for n in 0..500 {
        std::fs::write(dir.path().join(format!(".taskfast-{pid}-{n}.part")), b"x").unwrap();
    }
    run(&ctx_for(&server), download(dir.path(), false))
        .await
        .expect("download beside another process's temp files");
    assert_eq!(std::fs::read(dir.path().join("logo.png")).unwrap(), PNG);
}
