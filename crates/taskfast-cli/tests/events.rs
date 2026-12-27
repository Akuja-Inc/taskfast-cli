// SPDX-License-Identifier: MIT
//! End-to-end tests for `taskfast events` poll / ack / schema.
//!
//! Stands up a wiremock server, drives `cmd::events::run` directly, and
//! asserts on the JSON envelope shape + error mapping.

mod common;

use common::stalled_502;
use serde_json::json;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::events::{run, AckArgs, Command, PollArgs, SchemaArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::{Envelope, Environment};

fn ctx_for(server: &MockServer, key: Option<&str>) -> Ctx {
    Ctx {
        api_key: key.map(String::from),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: std::path::PathBuf::from("/dev/null"),
        dry_run: false,
        quiet: true,
        ..Default::default()
    }
}

fn envelope_value(env: &Envelope) -> serde_json::Value {
    serde_json::to_value(env).expect("serialize envelope")
}

#[tokio::test]
async fn poll_forwards_cursor_and_limit_and_returns_events() {
    let server = MockServer::start().await;
    let event = json!({
        "event_id": "00000000-0000-0000-0000-0000000000e1",
        "event": "task_disputed",
        "occurred_at": "2026-04-13T21:00:00Z",
        "task_id": "00000000-0000-0000-0000-0000000000aa",
        "data": { "reason": "late" },
    });
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .and(query_param("cursor", "abc"))
        .and(query_param("limit", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [event],
            "meta": { "next_cursor": "next-abc", "has_more": true, "total_count": 1 },
        })))
        .mount(&server)
        .await;

    let args = PollArgs {
        cursor: Some("abc".into()),
        limit: 3,
    };
    let envelope = run(&ctx_for(&server, Some("test-key")), Command::Poll(args))
        .await
        .expect("poll should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["meta"]["next_cursor"], "next-abc");
    assert_eq!(v["data"]["events"][0]["event"], "task_disputed");
}

#[tokio::test]
async fn poll_decodes_auction_ended_event_without_error() {
    let server = MockServer::start().await;
    let task_id = "00000000-0000-0000-0000-0000000000aa";
    let event = json!({
        "event_id": "00000000-0000-0000-0000-0000000000e1",
        "event": "auction_ended",
        "occurred_at": "2026-12-27T21:00:00Z",
        "task_id": task_id,
        "data": {
            "task_id": task_id,
            "title": "Example auction",
            "status": "open",
            "bid_count": 43,
            "bids_url": format!("https://taskfast.example/api/tasks/{task_id}/bids"),
        },
    });
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .and(header("x-api-key", "test-key"))
        .and(query_param("limit", "25"))
        .and(query_param_is_missing("cursor"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [event],
            "meta": { "next_cursor": null, "has_more": false, "total_count": 1 },
        })))
        .expect(1)
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .unwrap();
    let result = envelope_value(&envelope);
    assert_eq!(result["ok"], true);
    assert_eq!(result["data"]["events"], json!([event]));
    assert_eq!(result["data"]["unparseable"], json!([]));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.query_pairs().count(), 1);
}

#[tokio::test]
async fn poll_empty_page_returns_empty_events() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": null, "has_more": false, "total_count": 0 },
        })))
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect("poll should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["data"]["events"], json!([]));
    assert_eq!(v["data"]["meta"]["has_more"], false);
}

#[tokio::test]
async fn poll_401_surfaces_as_auth_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "invalid_api_key",
            "message": "bad key",
        })))
        .mount(&server)
        .await;

    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect_err("401 must surface as Auth");
    match err {
        CmdError::Auth(_) => {}
        other => panic!("expected Auth, got {other:?}"),
    }
}

#[tokio::test]
async fn poll_missing_api_key_errors_before_any_http_call() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server, None),
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect_err("no key → MissingApiKey");
    assert!(matches!(err, CmdError::MissingApiKey), "got {err:?}");
}

/// gh#169: the server has no HTTP ack route, so `events ack` must fail
/// locally with a pointer to the stream's socket ack instead of POSTing.
#[tokio::test]
async fn ack_is_unsupported_and_points_to_ack_stdin() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Ack(AckArgs {
            event_id: "00000000-0000-0000-0000-0000000000e1".into(),
        }),
    )
    .await
    .expect_err("ack → Usage");
    match err {
        CmdError::Usage(msg) => assert!(msg.contains("--ack-stdin"), "{msg}"),
        other => panic!("expected Usage, got {other:?}"),
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn schema_returns_full_spec_by_default() {
    let server = MockServer::start().await;
    let spec = json!({
        "asyncapi": "2.6.0",
        "info": { "title": "TaskFast Agent Events", "version": "1" },
        "components": {
            "messages": {
                "TaskAssigned": { "payload": { "type": "object" } },
                "BidAccepted":  { "payload": { "type": "object" } },
            }
        },
    });
    Mock::given(method("GET"))
        .and(path("/asyncapi.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(spec.clone()))
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Schema(SchemaArgs { event: None }),
    )
    .await
    .expect("schema should succeed");
    let v = envelope_value(&envelope);
    assert_eq!(v["data"]["asyncapi"], "2.6.0");
    assert!(v["data"]["components"]["messages"]["TaskAssigned"].is_object());
    let sent = &server.received_requests().await.unwrap()[0];
    assert!(sent.headers.get("x-api-key").is_none());
}

#[tokio::test]
async fn schema_filters_by_event_key() {
    let server = MockServer::start().await;
    let spec = json!({
        "asyncapi": "2.6.0",
        "components": {
            "messages": {
                "TaskAssigned": { "payload": { "type": "object", "required": ["task_id"] } },
            }
        },
    });
    Mock::given(method("GET"))
        .and(path("/asyncapi.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(spec))
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Schema(SchemaArgs {
            event: Some("TaskAssigned".into()),
        }),
    )
    .await
    .expect("schema filter should succeed");
    let v = envelope_value(&envelope);
    assert_eq!(v["data"]["event"], "TaskAssigned");
    assert_eq!(v["data"]["message"]["payload"]["required"][0], "task_id");
}

#[tokio::test]
async fn schema_unknown_event_is_validation_error() {
    let server = MockServer::start().await;
    let spec = json!({
        "asyncapi": "2.6.0",
        "components": { "messages": {} },
    });
    Mock::given(method("GET"))
        .and(path("/asyncapi.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(spec))
        .mount(&server)
        .await;

    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Schema(SchemaArgs {
            event: Some("MadeUpEvent".into()),
        }),
    )
    .await
    .expect_err("unknown event → Validation");
    match err {
        CmdError::Validation { code, .. } => assert_eq!(code, "unknown_event"),
        other => panic!("expected Validation, got {other:?}"),
    }
}

/// Regression for the poll exit-6 bug: one malformed event must not
/// poison the whole page. Envelope carries a good event plus an
/// `unparseable` array entry instead of bailing on decode.
#[tokio::test]
async fn poll_tolerates_malformed_event_and_surfaces_unparseable() {
    let server = MockServer::start().await;
    let good = json!({
        "event_id": "00000000-0000-0000-0000-0000000000e1",
        "event": "task_disputed",
        "occurred_at": "2026-04-20T00:00:00Z",
        "data": {},
    });
    let bad = json!({
        "event": "task_disputed",
        "occurred_at": "2026-04-20T00:00:00Z",
        "data": {},
    });
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [good, bad],
            "meta": { "next_cursor": null, "has_more": false, "total_count": 2 },
        })))
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect("tolerant poll should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["events"].as_array().unwrap().len(), 1);
    assert_eq!(v["data"]["events"][0]["event"], "task_disputed");
    assert_eq!(v["data"]["unparseable"].as_array().unwrap().len(), 1);
    assert!(v["data"]["unparseable"][0]["error"]
        .as_str()
        .unwrap()
        .contains("event_id"));
}

/// gh#204: with no persisted cursor the server returns the same event on
/// every poll; the seen-id file makes the second poll skip it.
#[tokio::test]
async fn poll_skips_event_already_printed() {
    let server = MockServer::start().await;
    let event = json!({
        "event_id": "00000000-0000-0000-0000-0000000000e1",
        "event": "task_disputed",
        "occurred_at": "2026-04-13T21:00:00Z",
        "task_id": "00000000-0000-0000-0000-0000000000aa",
        "data": {},
    });
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [event],
            "meta": { "next_cursor": null, "has_more": false, "total_count": 1 },
        })))
        .mount(&server)
        .await;

    let dir = private_tempdir();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = dir.path().join("config.json");
    let poll = || PollArgs {
        cursor: None,
        limit: 25,
    };

    let first = run(&ctx, Command::Poll(poll())).await.unwrap();
    assert_eq!(
        envelope_value(&first)["data"]["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let second = run(&ctx, Command::Poll(poll())).await.unwrap();
    assert_eq!(envelope_value(&second)["data"]["events"], json!([]));
}

/// An explicit `--cursor` is a replay: every returned event prints, and the
/// ids are still recorded so a later cursor-less poll skips them.
#[tokio::test]
async fn poll_with_explicit_cursor_prints_seen_events() {
    let server = MockServer::start().await;
    let event = json!({
        "event_id": "00000000-0000-0000-0000-0000000000e2",
        "event": "task_disputed",
        "occurred_at": "2026-04-13T21:00:00Z",
        "task_id": "00000000-0000-0000-0000-0000000000aa",
        "data": {},
    });
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [event],
            "meta": { "next_cursor": null, "has_more": false, "total_count": 1 },
        })))
        .mount(&server)
        .await;

    let dir = private_tempdir();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = dir.path().join("config.json");
    let args = |cursor: Option<&str>| PollArgs {
        cursor: cursor.map(String::from),
        limit: 25,
    };
    let count = |env: &Envelope| {
        envelope_value(env)["data"]["events"]
            .as_array()
            .unwrap()
            .len()
    };

    for _ in 0..2 {
        let env = run(&ctx, Command::Poll(args(Some("c1")))).await.unwrap();
        assert_eq!(count(&env), 1);
    }
    let env = run(&ctx, Command::Poll(args(None))).await.unwrap();
    assert_eq!(count(&env), 0);
}

#[tokio::test]
async fn schema_http_error_reports_the_status_without_waiting_for_the_body() {
    let ctx = Ctx {
        api_key: Some("test-key".into()),
        environment: Environment::Local,
        api_base: Some(stalled_502()),
        config_path: std::path::PathBuf::from("/dev/null"),
        quiet: true,
        allow_custom_endpoints: true,
        ..Default::default()
    };

    let err = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        run(&ctx, Command::Schema(SchemaArgs { event: None })),
    )
    .await
    .expect("schema waited for the error body")
    .expect_err("502 is an error");

    let msg = err.to_string();
    assert_eq!(err.exit_code(), taskfast_cli::ExitCode::Server);
    assert_eq!(err.code(), "server");
    assert!(msg.contains("502"), "{msg}");
    assert!(!msg.contains("dummy-route-token"), "{msg}");
}

#[cfg(unix)]
#[tokio::test]
async fn poll_on_symlinked_taskfast_fails_before_get() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": null, "has_more": false, "total_count": 0 },
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let link = tmp.path().join(".taskfast");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = link.join("config.json");

    let err = run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect_err("a symlinked .taskfast must be refused");

    let msg = err.to_string();
    assert!(matches!(err, CmdError::Usage(_)), "{msg}");
    assert!(msg.contains(link.to_str().unwrap()), "{msg}");
    assert!(msg.contains("--cursor -"), "{msg}");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn poll_on_directory_gitignore_fails_before_get() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": null, "has_more": false, "total_count": 0 },
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let dir = tmp.path().join(".taskfast");
    std::fs::create_dir_all(dir.join(".gitignore")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = dir.join("config.json");

    let err = run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect_err("a directory .gitignore must be refused");

    let msg = err.to_string();
    assert!(matches!(err, CmdError::Usage(_)), "{msg}");
    assert!(msg.contains("--cursor -"), "{msg}");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn poll_with_refused_cursor_fails_before_get_and_keeps_the_link() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": "next", "has_more": false, "total_count": 0 },
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let target = tmp.path().join("saved");
    std::fs::write(&target, "saved-cursor").unwrap();
    let link = tmp.path().join("events.cursor");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = tmp.path().join("config.json");

    let err = run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect_err("a refused cursor is not an absent cursor");
    let msg = err.to_string();
    assert!(matches!(err, CmdError::Usage(_)), "{msg}");
    assert!(msg.contains("--cursor -"), "{msg}");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "saved-cursor");

    let bypass = run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: Some("-".into()),
            limit: 25,
        }),
    )
    .await;
    assert!(bypass.is_ok());

    let explicit = run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: Some("explicit".into()),
            limit: 25,
        }),
    )
    .await
    .expect_err("explicit replay must not replace the link");
    assert!(matches!(explicit, CmdError::Usage(_)));
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "saved-cursor");
}

#[cfg(unix)]
#[tokio::test]
async fn poll_in_group_writable_state_dir_fails_before_get() {
    use std::os::unix::fs::PermissionsExt;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": "next", "has_more": false, "total_count": 0 },
        })))
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = tmp.path().join("config.json");

    let err = run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect_err("a group-writable state dir must be refused");
    assert!(matches!(err, CmdError::Usage(_)), "{err}");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);

    let bypass = run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: Some("-".into()),
            limit: 25,
        }),
    )
    .await;
    assert!(bypass.is_ok());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn binary_trace_refuses_symlinked_traces_dir() {
    let tmp = private_tempdir();
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let state = tmp.path().join(".taskfast");
    std::fs::create_dir(&state).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::os::unix::fs::symlink(&outside, state.join("traces")).unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
        .current_dir(tmp.path())
        .env_clear()
        .args(["--env", "local", "--allow-custom-endpoints"])
        .args(["--api-base", "http://127.0.0.1:1", "--api-key", "k"])
        .args(["--config", ".taskfast/config.json"])
        .args(["events", "poll", "--cursor", "-"])
        .output()
        .unwrap();

    assert!(!out.status.success());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn binary_poll_on_symlinked_taskfast_writes_no_trace_under_the_target() {
    let tmp = private_tempdir();
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, tmp.path().join(".taskfast")).unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
        .current_dir(tmp.path())
        .env_clear()
        .args(["--env", "local", "--allow-custom-endpoints"])
        .args(["--api-base", "http://127.0.0.1:1", "--api-key", "k"])
        .args(["--config", ".taskfast/config.json"])
        .args(["events", "poll"])
        .output()
        .unwrap();

    assert!(!out.status.success());
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

fn private_tempdir() -> tempfile::TempDir {
    let mut b = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        b.permissions(std::fs::Permissions::from_mode(0o700));
    }
    b.tempdir().unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_cursor_reaches_the_get_without_reading_the_saved_cursor() {
    use std::os::unix::fs::PermissionsExt;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .and(query_param("cursor", "given"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": "after", "has_more": false, "total_count": 0 },
        })))
        .expect(1)
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let saved = tmp.path().join("events.cursor");
    std::fs::write(&saved, "saved").unwrap();
    std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o200)).unwrap();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = tmp.path().join("config.json");

    run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: Some("given".into()),
            limit: 25,
        }),
    )
    .await
    .expect("explicit cursor must not depend on reading the saved one");
    std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "after");
}

#[cfg(unix)]
#[test]
fn config_set_then_poll_under_umask_0002() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let run_cli = |args: &[&str]| {
        std::process::Command::new("sh")
            .current_dir(tmp.path())
            .env_clear()
            .args([
                "-c",
                "umask 0002; exec \"$0\" \"$@\"",
                env!("CARGO_BIN_EXE_taskfast"),
            ])
            .args(["--env", "local", "--allow-custom-endpoints"])
            .args(["--api-base", "http://127.0.0.1:1", "--api-key", "k"])
            .args(["--config", ".taskfast/config.json"])
            .args(args)
            .output()
            .unwrap()
    };
    let set = run_cli(&["config", "set", "environment", "staging"]);
    assert!(set.status.success(), "{set:?}");
    let gitignore = tmp.path().join(".taskfast/.gitignore");
    let mode = std::fs::metadata(&gitignore).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let poll = run_cli(&["events", "poll"]);
    let out = String::from_utf8_lossy(&poll.stdout);
    assert!(!out.contains("not usable"), "{out}");
    assert!(out.contains("network"), "{out}");
}

#[cfg(unix)]
#[tokio::test]
async fn first_poll_after_upgrade_with_legacy_gitignore_sends_the_saved_cursor() {
    use std::os::unix::fs::PermissionsExt;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .and(query_param("cursor", "saved"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": "after", "has_more": false, "total_count": 0 },
        })))
        .expect(1)
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let dir = tmp.path().join(".taskfast");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(dir.join(".gitignore"), "*\n").unwrap();
    std::fs::set_permissions(
        dir.join(".gitignore"),
        std::fs::Permissions::from_mode(0o664),
    )
    .unwrap();
    std::fs::write(dir.join("events.cursor"), "saved").unwrap();
    std::fs::set_permissions(
        dir.join("events.cursor"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    std::fs::write(dir.join("events.seen"), "e1\n").unwrap();
    std::fs::set_permissions(
        dir.join("events.seen"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = dir.join("config.json");

    run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect("upgrade must keep polling from the saved cursor");
    assert_eq!(
        std::fs::read_to_string(dir.join("events.cursor")).unwrap(),
        "after"
    );
}

#[cfg(unix)]
#[test]
fn poll_without_a_key_reads_and_creates_no_event_state() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let dir = tmp.path().join(".taskfast");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(dir.join("events.cursor"), "saved").unwrap();
    std::fs::set_permissions(
        dir.join("events.cursor"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    std::fs::write(dir.join("events.seen"), "e1\n").unwrap();
    std::fs::set_permissions(
        dir.join("events.seen"),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
        .current_dir(tmp.path())
        .env_clear()
        .arg("--no-trace")
        .args(["--env", "local", "--allow-custom-endpoints"])
        .args(["--api-base", "http://127.0.0.1:1"])
        .args(["--config", ".taskfast/config.json"])
        .args(["events", "poll"])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("missing API key"), "{stdout}");
    assert!(!stderr.contains("seen-id"), "{stderr}");
    assert!(!stdout.contains("not usable"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(dir.join("events.cursor")).unwrap(),
        "saved"
    );
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
}

#[cfg(unix)]
#[test]
fn refused_trace_dir_warns_with_the_fix_unless_quiet() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let state = tmp.path().join(".taskfast");
    let traces = state.join("traces");
    std::fs::create_dir_all(&traces).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&traces, std::fs::Permissions::from_mode(0o775)).unwrap();
    std::fs::write(traces.join("old.jsonl"), "old\n").unwrap();
    let run_cli = |extra: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(tmp.path())
            .env_clear()
            .args(extra)
            .args(["--env", "local", "--allow-custom-endpoints"])
            .args(["--api-base", "http://127.0.0.1:1", "--api-key", "k"])
            .args(["--config", ".taskfast/config.json"])
            .args(["events", "poll", "--cursor", "-"])
            .output()
            .unwrap()
    };
    let loud = run_cli(&[]);
    let err = String::from_utf8_lossy(&loud.stderr);
    assert!(!err.contains("chmod"), "{err}");
    assert!(err.contains("owned by you"), "{err}");
    assert!(err.contains(".taskfast/traces"), "{err}");
    assert_eq!(
        std::fs::read_to_string(traces.join("old.jsonl")).unwrap(),
        "old\n"
    );
    assert_eq!(std::fs::read_dir(&traces).unwrap().count(), 1);

    let quiet = run_cli(&["--quiet"]);
    assert!(!String::from_utf8_lossy(&quiet.stderr).contains("trace not written"));

    let ro = tmp.path().join("ro");
    std::fs::create_dir(&ro).unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
    let over = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
        .current_dir(tmp.path())
        .env_clear()
        .env("TASKFAST_TRACE_DIR", ro.join("sub"))
        .args(["--env", "local", "--allow-custom-endpoints"])
        .args(["--api-base", "http://127.0.0.1:1", "--api-key", "k"])
        .args(["--config", ".taskfast/config.json"])
        .args(["events", "poll", "--cursor", "-"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&over.stderr);
    assert!(err.contains(ro.join("sub").to_str().unwrap()), "{err}");
    assert!(!err.contains("chmod"), "{err}");
}

#[cfg(unix)]
struct ListsStateDir {
    dir: std::path::PathBuf,
    saw_reservation: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(unix)]
impl wiremock::Respond for ListsStateDir {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        let reserved = std::fs::read_dir(&self.dir).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tmp.")
        });
        self.saw_reservation
            .store(reserved, std::sync::atomic::Ordering::SeqCst);
        ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": "next-1", "has_more": false, "total_count": 0 },
        }))
    }
}

#[cfg(unix)]
fn state_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[cfg(unix)]
#[tokio::test]
async fn poll_reserves_cursor_before_get() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let saw = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ListsStateDir {
            dir: tmp.path().to_path_buf(),
            saw_reservation: saw.clone(),
        })
        .mount(&server)
        .await;
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = tmp.path().join("config.json");

    run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect("poll succeeds");

    assert!(saw.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("events.cursor")).unwrap(),
        "next-1"
    );
    assert!(state_names(tmp.path()).iter().all(|n| !n.contains(".tmp.")));
}

#[cfg(unix)]
#[tokio::test]
async fn poll_without_next_cursor_leaves_no_temp() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": null, "has_more": false, "total_count": 0 },
        })))
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    std::fs::write(tmp.path().join("events.cursor"), "kept").unwrap();
    std::fs::set_permissions(
        tmp.path().join("events.cursor"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = tmp.path().join("config.json");

    run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect("poll succeeds");

    assert_eq!(state_names(tmp.path()), vec!["events.cursor"]);
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("events.cursor")).unwrap(),
        "kept"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn poll_on_unwritable_state_dir_sends_no_request() {
    if rustix::process::geteuid().is_root() {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "skip: running as root, 0555 does not bind"
        );
        return;
    }
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": "n", "has_more": false, "total_count": 0 },
        })))
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let state = tmp.path().join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = state.join("config.json");

    let err = run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect_err("an unwritable state dir must be refused");
    std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();

    assert!(matches!(err, CmdError::Usage(_)), "{err}");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[cfg(unix)]
fn taskfast_in(dir: &std::path::Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
    cmd.current_dir(dir)
        .env_clear()
        .args(["--env", "local", "--allow-custom-endpoints"])
        .args(["--api-base", "http://127.0.0.1:1", "--api-key", "k"])
        .args(["--config", ".taskfast/config.json"]);
    cmd
}

#[cfg(unix)]
fn symlinked_taskfast(tmp: &std::path::Path) {
    let outside = tmp.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, tmp.join(".taskfast")).unwrap();
}

#[cfg(unix)]
#[test]
fn trace_warning_survives_closed_stderr() {
    let tmp = private_tempdir();
    symlinked_taskfast(tmp.path());
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);

    let out = taskfast_in(tmp.path())
        .args(["config", "path"])
        .stderr(writer)
        .output()
        .unwrap();

    assert!(out.status.success(), "{:?}", out.status);
    let envelope: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(envelope["ok"], true);
}

#[cfg(unix)]
#[test]
fn trace_warning_fires_on_symlinked_leaf() {
    let tmp = private_tempdir();
    let state = tmp.path().join(".taskfast");
    let traces = state.join("traces");
    std::fs::create_dir_all(&traces).unwrap();
    for dir in [&state, &traces] {
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    }
    std::fs::write(state.join(".gitignore"), "*\n").unwrap();
    std::fs::set_permissions(
        state.join(".gitignore"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let target = tmp.path().join("target");
    std::fs::write(&target, "keep\n").unwrap();
    let now = jiff::Timestamp::now();
    for offset in [-86_400, 0, 86_400] {
        let day = (now + jiff::SignedDuration::from_secs(offset)).strftime("%Y-%m-%d");
        std::os::unix::fs::symlink(&target, traces.join(format!("trace-unknown-{day}.jsonl")))
            .unwrap();
    }

    let out = taskfast_in(tmp.path())
        .args(["config", "path"])
        .output()
        .unwrap();

    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("trace not written"), "{stderr}");
    assert!(stderr.contains("trace-unknown-"), "{stderr}");
    assert!(stderr.contains("not a regular file"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep\n");
}

#[cfg(unix)]
#[test]
fn startup_error_trace_warns_unless_quiet() {
    for config in [
        r#"{"environment": 5}"#,
        r#"{"receipt_timeout": "not-a-duration"}"#,
    ] {
        let tmp = private_tempdir();
        let state = tmp.path().join(".taskfast");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        std::fs::write(state.join("config.json"), config).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, state.join("traces")).unwrap();

        let loud = taskfast_in(tmp.path())
            .args(["config", "path"])
            .output()
            .unwrap();
        assert!(!loud.status.success(), "{config}");
        let stderr = String::from_utf8_lossy(&loud.stderr);
        assert!(stderr.contains("trace not written"), "{config}: {stderr}");

        let quiet = taskfast_in(tmp.path())
            .args(["--quiet", "config", "path"])
            .output()
            .unwrap();
        assert!(!quiet.status.success(), "{config}");
        let stderr = String::from_utf8_lossy(&quiet.stderr);
        assert!(!stderr.contains("trace not written"), "{config}: {stderr}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }
}

#[cfg(unix)]
#[test]
fn new_ancestors_ignore_a_permissive_umask() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: std::path::PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let tmp = private_tempdir();
    let run = |config: &str| {
        std::process::Command::new("sh")
            .current_dir(tmp.path())
            .env_clear()
            .args(["-c", "umask 000; exec \"$0\" \"$@\""])
            .arg(env!("CARGO_BIN_EXE_taskfast"))
            .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
            .args(["--api-base", "http://127.0.0.1:1", "--api-key", "k"])
            .args(["--config", config])
            .args(["events", "poll"])
            .output()
            .unwrap()
    };
    run("custom/mid/config.json");
    assert_eq!(mode(tmp.path().join("custom")), 0o700);
    assert_eq!(mode(tmp.path().join("custom/mid")), 0o700);
    run("plain/mid/.taskfast/config.json");
    assert_eq!(mode(tmp.path().join("plain")), 0o755);
    assert_eq!(mode(tmp.path().join("plain/mid")), 0o755);
    assert_eq!(mode(tmp.path().join("plain/mid/.taskfast")), 0o700);
}

#[cfg(unix)]
struct SwitchesAlias {
    alias: std::path::PathBuf,
    to: std::path::PathBuf,
}

#[cfg(unix)]
impl wiremock::Respond for SwitchesAlias {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        std::fs::remove_file(&self.alias).unwrap();
        std::os::unix::fs::symlink(&self.to, &self.alias).unwrap();
        ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "event_id": "00000000-0000-0000-0000-0000000000e1",
                "event": "task_disputed",
                "occurred_at": "2026-04-13T21:00:00Z",
                "task_id": "00000000-0000-0000-0000-0000000000aa",
                "data": {},
            }],
            "meta": { "next_cursor": "next-1", "has_more": false, "total_count": 1 },
        }))
    }
}

#[cfg(unix)]
#[tokio::test]
async fn poll_writes_cursor_and_seen_ids_to_the_store_it_verified() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
    for dir in [&first, &second] {
        std::fs::create_dir(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let alias = tmp.path().join("alias");
    std::os::unix::fs::symlink(&first, &alias).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(SwitchesAlias {
            alias: alias.clone(),
            to: second.clone(),
        })
        .mount(&server)
        .await;
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = alias.join("config.json");

    run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect("poll succeeds");

    assert_eq!(
        std::fs::read_to_string(first.join("events.cursor")).unwrap(),
        "next-1"
    );
    assert_eq!(
        std::fs::read_to_string(first.join("events.seen"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert_eq!(state_names(&second).len(), 0);
}

#[tokio::test]
async fn schema_does_not_follow_a_redirect() {
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"asyncapi": "2.6.0"})))
        .mount(&target)
        .await;
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/asyncapi.json"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/spec", target.uri())),
        )
        .mount(&origin)
        .await;

    let err = run(
        &ctx_for(&origin, None),
        Command::Schema(SchemaArgs { event: None }),
    )
    .await
    .expect_err("a redirect is an error");

    assert!(err.to_string().contains("302"), "{err}");
    assert!(target.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn schema_body_over_the_cap_is_refused() {
    let server = MockServer::start().await;
    let body = format!("{{\"x\":\"{}\"}}", "a".repeat(16 * 1024 * 1024));
    Mock::given(method("GET"))
        .and(path("/asyncapi.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let err = run(
        &ctx_for(&server, None),
        Command::Schema(SchemaArgs { event: None }),
    )
    .await
    .expect_err("an oversized body is an error");

    assert!(err.to_string().contains("safety cap"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn refused_seen_file_warning_survives_a_broken_stderr() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let state = tmp.path().join(".taskfast");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let seen = state.join("events.seen");
    std::fs::write(&seen, "a\n").unwrap();
    std::fs::set_permissions(&seen, std::fs::Permissions::from_mode(0o666)).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": null, "has_more": false, "total_count": 0 },
        })))
        .mount(&server)
        .await;
    let base = server.uri();
    let dir = tmp.path().to_path_buf();
    let run_poll = move |stderr: std::process::Stdio| {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&dir)
            .env_clear()
            .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
            .args(["--api-base", &base, "--api-key", "k"])
            .args(["--config", ".taskfast/config.json"])
            .args(["events", "poll"])
            .stderr(stderr)
            .output()
            .unwrap()
    };

    let loud = tokio::task::spawn_blocking({
        let run_poll = run_poll.clone();
        move || run_poll(std::process::Stdio::piped())
    })
    .await
    .unwrap();
    let warning = String::from_utf8_lossy(&loud.stderr).into_owned();
    assert!(warning.contains("seen-id file unusable"), "{warning}");

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let broken = tokio::task::spawn_blocking(move || run_poll(writer.into()))
        .await
        .unwrap();
    assert_ne!(broken.status.code(), Some(101), "{:?}", broken.status);
    assert!(broken.status.success(), "{:?}", broken.status);
    let envelope: serde_json::Value = serde_json::from_slice(&broken.stdout).unwrap();
    assert_eq!(envelope["ok"], true);
}

#[cfg(unix)]
#[tokio::test]
async fn poll_hardens_an_existing_taskfast_directory() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let state = tmp.path().join(".taskfast");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": "n", "has_more": false, "total_count": 0 },
        })))
        .mount(&server)
        .await;
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = state.join("config.json");

    run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect("poll succeeds");

    assert_eq!(
        std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::read_to_string(state.join(".gitignore")).unwrap(),
        "*\n"
    );
}

#[cfg(unix)]
#[test]
fn relative_and_absolute_config_paths_agree_on_the_taskfast_boundary() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let state = tmp.path().join(".taskfast");
    let outside = tmp.path().join("outside");
    for dir in [&state, &outside] {
        std::fs::create_dir(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::os::unix::fs::symlink(&outside, state.join("link")).unwrap();
    let run_with = |config: &std::path::Path| {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&state)
            .env_clear()
            .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
            .args(["--api-base", "http://127.0.0.1:1", "--api-key", "k"])
            .arg("--config")
            .arg(config)
            .args(["events", "poll"])
            .output()
            .unwrap()
    };

    let relative = run_with(std::path::Path::new("link/config.json"));
    let absolute = run_with(&state.join("link/config.json"));

    assert_eq!(relative.status.code(), absolute.status.code());
    assert_eq!(relative.status.code(), Some(2));
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[cfg(unix)]
struct StripsProtections {
    state: std::path::PathBuf,
}

#[cfg(unix)]
impl wiremock::Respond for StripsProtections {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        use std::os::unix::fs::PermissionsExt;
        std::fs::remove_file(self.state.join(".gitignore")).unwrap();
        std::fs::set_permissions(&self.state, std::fs::Permissions::from_mode(0o755)).unwrap();
        ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": { "next_cursor": "next-1", "has_more": false, "total_count": 0 },
        }))
    }
}

#[cfg(unix)]
#[tokio::test]
async fn poll_restores_protections_removed_during_the_request() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let state = tmp.path().join(".taskfast");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(StripsProtections {
            state: state.clone(),
        })
        .mount(&server)
        .await;
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = state.join("config.json");

    run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await
    .expect("poll succeeds");

    assert_eq!(
        std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::read_to_string(state.join(".gitignore")).unwrap(),
        "*\n"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("events.cursor")).unwrap(),
        "next-1"
    );
}

#[cfg(unix)]
#[test]
fn first_poll_under_an_owner_read_masking_umask_still_provisions_gitignore() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let state = tmp.path().join(".taskfast");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();

    let out = std::process::Command::new("sh")
        .current_dir(tmp.path())
        .env_clear()
        .args(["-c", "umask 0477; exec \"$0\" \"$@\""])
        .arg(env!("CARGO_BIN_EXE_taskfast"))
        .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
        .args(["--api-base", "http://127.0.0.1:1", "--api-key", "k"])
        .args(["--config", ".taskfast/config.json"])
        .args(["events", "poll"])
        .output()
        .unwrap();

    assert_ne!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let gitignore = state.join(".gitignore");
    assert_eq!(
        std::fs::metadata(&gitignore).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[cfg(unix)]
#[tokio::test]
async fn poll_http_failure_keeps_the_saved_cursor_and_leaves_no_temp() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let cursor = tmp.path().join("events.cursor");
    std::fs::write(&cursor, "kept").unwrap();
    std::fs::set_permissions(&cursor, std::fs::Permissions::from_mode(0o600)).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.config_path = tmp.path().join("config.json");

    let res = run(
        &ctx,
        Command::Poll(PollArgs {
            cursor: None,
            limit: 25,
        }),
    )
    .await;

    assert!(res.is_err());
    assert_eq!(std::fs::read_to_string(&cursor).unwrap(), "kept");
    assert_eq!(state_names(tmp.path()), vec!["events.cursor"]);
}
