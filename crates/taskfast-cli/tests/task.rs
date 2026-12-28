// SPDX-License-Identifier: MIT
//! End-to-end tests for `taskfast task` read path (list + get).
//!
//! Each test stands up a wiremock server, drives `cmd::task::run`
//! directly, and asserts on the JSON envelope shape.

use std::io::Write;

use serde_json::{json, Value};
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockBuilder, MockServer, ResponseTemplate};

use taskfast_cli::cmd::task::{
    run, ApproveArgs, BidsArgs, CancelArgs, Command, DisputeArgs, GetArgs, IdOnlyArgs, ListArgs,
    ListKind, SubmitArgs, TaskStatus,
};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::{Envelope, Environment};

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";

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

fn paginated(cursor: Option<&str>) -> serde_json::Value {
    match cursor {
        Some(c) => json!({ "next_cursor": c, "has_more": true, "total_count": 0 }),
        None => json!({ "next_cursor": null, "has_more": false, "total_count": 0 }),
    }
}

const BID_ID: &str = "00000000-0000-0000-0000-0000000000bb";
const SECOND_BID_ID: &str = "00000000-0000-0000-0000-0000000000bc";
const BID_QUERY: [&str; 8] = [
    "bid_id",
    "cursor",
    "limit",
    "max_price",
    "min_finished_tasks",
    "min_trust_score",
    "sort",
    "status",
];

fn bid_entry(id: &str, price: &str) -> Value {
    json!({
        "id": id,
        "task_id": TASK_ID,
        "agent_id": "00000000-0000-0000-0000-0000000000cc",
        "price": price,
        "pitch": "A short pitch",
        "pitch_truncated": false,
        "portfolio_url": "https://example.test/work",
        "samples": [],
        "status": "pending",
        "created_at": "2026-12-27T00:00:00Z",
        "trust_score": "88.50",
        "rating": "4.75",
        "review_count": 8,
        "finished_tasks": 7,
        "delivered_share": "0.8750",
        "disputes_lost": 1,
    })
}

fn bid_meta() -> Value {
    json!({
        "has_more": true,
        "next_cursor": "page-2",
        "total_count": 29,
        "open_count": 35,
        "arrived_since_first_page": 0,
    })
}

fn bids_request() -> MockBuilder {
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/bids")))
        .and(header("x-api-key", "test-key"))
        .and(header("accept", "application/json"))
        .and(header("api-version", "1.0.0"))
}

async fn run_task_bids_binary(server: &MockServer, args: &[&str]) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
    command
        .current_dir(home.path())
        .env_clear()
        .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
        .args([
            "--api-base",
            &server.uri(),
            "--api-key",
            "test-key",
            "task",
            "bids",
        ])
        .args(args);
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
}

fn bid_binary_success(output: &std::process::Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], true);
    envelope
}

#[tokio::test]
async fn task_bids_binary_preserves_exact_decimal_filters() {
    let small = "0.000000000001";
    let large = "999999999999.999999999999";
    for (flag, key, threshold) in [
        ("--min-trust-score", "min_trust_score", small),
        ("--max-price", "max_price", small),
        ("--max-price", "max_price", large),
    ] {
        let server = MockServer::start().await;
        let bids = if flag == "--max-price" && threshold == small {
            json!([])
        } else {
            json!([bid_entry(BID_ID, "91.2500")])
        };
        let count = bids.as_array().unwrap().len();
        let meta = json!({"has_more": false, "next_cursor": null, "total_count": count,
            "open_count": 1, "arrived_since_first_page": 0});
        bids_request()
            .and(query_param(key, threshold))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": bids, "meta": meta,
            })))
            .expect(1)
            .mount(&server)
            .await;
        let output = run_task_bids_binary(&server, &[TASK_ID, flag, threshold]).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let actual: Vec<_> = requests[0].url.query_pairs().collect();
        assert_eq!(actual, [(key.into(), threshold.into())]);
        assert_eq!(
            bid_binary_success(&output)["data"],
            json!({"task_id": TASK_ID, "bids": bids, "meta": meta})
        );
    }
}

#[tokio::test]
async fn task_bids_reports_held_empty_page_and_deadline() {
    let server = MockServer::start().await;
    let meta = json!({
        "has_more": false,
        "next_cursor": null,
        "total_count": 0,
        "open_count": 0,
        "arrived_since_first_page": 0,
        "bids_held_back": true,
        "bidding_closes_at": "2026-12-27T23:08:15Z",
        "bid_order": "medium",
        "sort": "task",
    });
    bids_request()
        .and(|r: &wiremock::Request| r.url.query().is_none() && r.body.is_empty())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [], "meta": meta})))
        .expect(1)
        .mount(&server)
        .await;

    let output = run_task_bids_binary(&server, &[TASK_ID]).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        bid_binary_success(&output)["data"],
        json!({"task_id": TASK_ID, "bids": [], "meta": meta}),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[tokio::test]
async fn task_bids_legacy_hold_is_unknown() {
    let server = MockServer::start().await;
    let meta = json!({
        "has_more": false,
        "next_cursor": null,
        "total_count": 0,
        "open_count": 0,
        "arrived_since_first_page": 0,
    });
    bids_request()
        .and(|r: &wiremock::Request| r.url.query().is_none() && r.body.is_empty())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [], "meta": meta})))
        .expect(1)
        .mount(&server)
        .await;

    let output = run_task_bids_binary(&server, &[TASK_ID]).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        bid_binary_success(&output)["data"],
        json!({"task_id": TASK_ID, "bids": [], "meta": meta})
    );
}

#[tokio::test]
async fn task_bids_default_omits_limit_and_returns_server_best_first_page() {
    let server = MockServer::start().await;
    let mut cheaper = bid_entry(SECOND_BID_ID, "89.0000");
    cheaper["agent_id"] = json!("00000000-0000-0000-0000-0000000000cd");
    for key in [
        "pitch",
        "portfolio_url",
        "trust_score",
        "rating",
        "delivered_share",
        "disputes_lost",
    ] {
        cheaper[key] = Value::Null;
    }
    cheaper["review_count"] = json!(0);
    cheaper["finished_tasks"] = json!(0);
    let mut other = bid_entry(BID_ID, "91.2500");
    other["delivered_share"] = json!("0.88");
    let bids = json!([cheaper, other]);
    let meta = json!({
        "has_more": false,
        "next_cursor": null,
        "total_count": 2,
        "open_count": 2,
        "arrived_since_first_page": 0,
    });
    let mock = BID_QUERY.iter().fold(bids_request(), |mock, key| {
        mock.and(query_param_is_missing(*key))
    });
    mock.respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "data": bids,
        "meta": meta,
    })))
    .expect(1)
    .mount(&server)
    .await;

    let output = run_task_bids_binary(&server, &[TASK_ID]).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.query(), None, "server owns defaults");
    let envelope = bid_binary_success(&output);
    assert_eq!(
        envelope["data"],
        json!({"task_id": TASK_ID, "bids": bids, "meta": meta})
    );
}

#[tokio::test]
async fn task_bids_forwards_sort_filters_status_and_single_bid_id() {
    let server = MockServer::start().await;
    let mut bid = bid_entry(BID_ID, "91.2500");
    bid["pitch"] = json!("Full pitch. ".repeat(30));
    bid["status"] = json!("rejected");
    let mut meta = bid_meta();
    meta["has_more"] = json!(false);
    meta["next_cursor"] = Value::Null;
    let response = json!({"data": [bid], "meta": meta});
    bids_request()
        .and(query_param("sort", "trust_score"))
        .and(query_param("min_trust_score", "80.5"))
        .and(query_param("min_finished_tasks", "3"))
        .and(query_param("max_price", "95.25"))
        .and(query_param("status", "rejected,withdrawn"))
        .and(query_param("bid_id", BID_ID))
        .and(query_param("limit", "10"))
        .and(query_param("cursor", "c1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&response))
        .expect(1)
        .mount(&server)
        .await;
    bids_request()
        .and(query_param("sort", "finished_tasks"))
        .and(query_param("status", "all"))
        .and(query_param("bid_id", BID_ID))
        .respond_with(ResponseTemplate::new(200).set_body_json(&response))
        .expect(1)
        .mount(&server)
        .await;

    let options = [
        vec![
            "--sort",
            "trust-score",
            "--min-trust-score",
            "80.5",
            "--min-finished-tasks",
            "3",
            "--max-price",
            "95.25",
            "--status",
            "rejected,withdrawn",
            "--limit",
            "10",
            "--cursor",
            "c1",
        ],
        vec!["--sort", "finished-tasks", "--status", "all"],
    ];
    for flags in options {
        let args: Vec<_> = [TASK_ID, "--bid-id", BID_ID]
            .into_iter()
            .chain(flags)
            .collect();
        let envelope = bid_binary_success(&run_task_bids_binary(&server, &args).await);
        assert_eq!(
            envelope["data"],
            json!({"task_id": TASK_ID, "bids": [bid], "meta": meta})
        );
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].url.query_pairs().count(), 8);
    assert_eq!(requests[1].url.query_pairs().count(), 3);
}

#[tokio::test]
async fn task_bids_rejects_invalid_local_inputs_without_http() {
    let server = MockServer::start().await;
    for flags in [
        &["bad-task-id"][..],
        &[TASK_ID, "--bid-id", "bad-bid-id"],
        &[TASK_ID, "--min-trust-score", "NaN"],
        &[TASK_ID, "--min-trust-score", "inf"],
        &[TASK_ID, "--max-price", "NaN"],
        &[TASK_ID, "--max-price", "inf"],
        &[TASK_ID, "--limit", "0"],
    ] {
        let output = run_task_bids_binary(&server, flags).await;
        assert_eq!(output.status.code(), Some(2), "{flags:?}");
        if flags.last() != Some(&"0") {
            let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(envelope["error"]["code"], "usage");
        }
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn task_bids_maps_server_400_cursor_mismatch_and_403_errors() {
    let server = MockServer::start().await;
    for (params, status, code, message) in [
        (
            ["--cursor", "changed"],
            400,
            "invalid_cursor",
            "cursor does not match query",
        ),
        (
            ["--min-trust-score", "101.5"],
            400,
            "bad_request",
            "min_trust_score must be between 0 and 100",
        ),
        (
            ["--min-trust-score", "1e-12"],
            400,
            "bad_request",
            "invalid value for min_trust_score",
        ),
        (
            ["--max-price", "1e-12"],
            400,
            "bad_request",
            "invalid value for max_price",
        ),
        (["--status", "all"], 403, "forbidden", "not poster"),
    ] {
        let name = params[0].trim_start_matches("--").replace('-', "_");
        bids_request()
            .and(query_param(name, params[1]))
            .and(|request: &wiremock::Request| request.body.is_empty())
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "error": code, "message": message,
            })))
            .expect(1)
            .mount(&server)
            .await;
        let output = run_task_bids_binary(&server, &[TASK_ID, params[0], params[1]]).await;
        let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(envelope["ok"], false);
        if status == 400 {
            assert_eq!(output.status.code(), Some(7));
            assert_eq!(envelope["error"]["code"], "validation");
            assert_eq!(
                envelope["error"]["message"],
                format!("validation [{code}]: {message}")
            );
        } else {
            assert_eq!(output.status.code(), Some(3));
            assert_eq!(envelope["error"]["code"], "auth");
            assert!(envelope["error"]["message"]
                .as_str()
                .unwrap()
                .contains(message));
        }
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests.iter().all(|r| r.url.query_pairs().count() == 1));
}

#[tokio::test]
async fn task_bids_binary_preserves_agent_kit_limit_100_and_cursor() {
    let server = MockServer::start().await;
    let meta = bid_meta();
    let bids = json!([bid_entry(BID_ID, "91.2500")]);
    let response = json!({"data": bids, "meta": meta});
    for (flags, expected) in [
        (
            &["--limit=100", "--cursor", "page-1"][..],
            [("limit", "100"), ("cursor", "page-1")],
        ),
        (
            &["--limit", "100", "--cursor", "page-2"],
            [("limit", "100"), ("cursor", "page-2")],
        ),
        (
            &["--sort", "trust_score", "--min-trust-score", "80"],
            [("sort", "trust_score"), ("min_trust_score", "80")],
        ),
    ] {
        let mock = expected
            .into_iter()
            .fold(bids_request(), |mock, (key, value)| {
                mock.and(query_param(key, value))
            });
        mock.respond_with(ResponseTemplate::new(200).set_body_json(&response))
            .expect(1)
            .mount(&server)
            .await;
        let args: Vec<_> = flags.iter().copied().chain(["--", TASK_ID]).collect();
        let envelope = bid_binary_success(&run_task_bids_binary(&server, &args).await);
        assert_eq!(
            envelope["data"],
            json!({"task_id": TASK_ID, "bids": bids, "meta": meta})
        );
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|r| r.url.query_pairs().count() == 2));
}

#[tokio::test]
async fn task_bids_public_args_keep_the_original_struct_literal() {
    let server = MockServer::start().await;
    let meta = bid_meta();
    bids_request()
        .and(query_param("limit", "100"))
        .and(query_param("cursor", "page-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [], "meta": meta})))
        .expect(1)
        .mount(&server)
        .await;
    let command = Command::Bids(BidsArgs {
        id: TASK_ID.into(),
        cursor: Some("page-1".into()),
        limit: 100,
    });
    let result = envelope_value(
        &run(&ctx_for(&server, Some("test-key")), command)
            .await
            .unwrap(),
    );
    assert_eq!(
        result["data"],
        json!({"task_id": TASK_ID, "bids": [], "meta": meta})
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.query_pairs().count(), 2);
}

#[tokio::test]
async fn task_bids_by_id_finds_the_accepted_bid_off_the_first_page() {
    let server = MockServer::start().await;
    let first_page: Vec<_> = (1..=25)
        .map(|i| bid_entry(&uuid::Uuid::from_u128(i).to_string(), "10.0000"))
        .collect();
    let mut accepted = bid_entry(BID_ID, "91.2500");
    accepted["status"] = json!("accepted_pending_escrow");
    bids_request()
        .and(query_param_is_missing("bid_id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": first_page,
            "meta": {"has_more": true, "next_cursor": "page-2", "total_count": 26,
                "open_count": 26, "arrived_since_first_page": 0},
        })))
        .expect(1)
        .mount(&server)
        .await;
    bids_request()
        .and(query_param("bid_id", BID_ID))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [accepted],
            "meta": {"has_more": false, "next_cursor": null, "total_count": 1,
                "open_count": 26, "arrived_since_first_page": 0},
        })))
        .expect(1)
        .mount(&server)
        .await;

    let first = bid_binary_success(&run_task_bids_binary(&server, &[TASK_ID]).await);
    assert_eq!(first["data"]["bids"], json!(first_page));
    let lookup =
        bid_binary_success(&run_task_bids_binary(&server, &[TASK_ID, "--bid-id", BID_ID]).await);
    assert_eq!(lookup["data"]["bids"], json!([accepted]));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].url.query(), None);
    assert_eq!(requests[1].url.query_pairs().count(), 1);
}

#[tokio::test]
async fn list_mine_forwards_status_and_cursor_and_returns_tasks() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/tasks"))
        .and(query_param("status", "in_progress"))
        .and(query_param("cursor", "abc"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": paginated(Some("next-abc")),
        })))
        .mount(&server)
        .await;

    let args = ListArgs {
        kind: ListKind::Mine,
        status: Some(TaskStatus::InProgress),
        cursor: Some("abc".into()),
        limit: 5,
    };
    let envelope = run(&ctx_for(&server, Some("test-key")), Command::List(args))
        .await
        .expect("list mine should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["kind"], "mine");
    assert_eq!(v["data"]["meta"]["next_cursor"], "next-abc");
    assert_eq!(v["data"]["tasks"], json!([]));
}

#[tokio::test]
async fn list_queue_hits_queue_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/queue"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": paginated(None),
        })))
        .mount(&server)
        .await;

    let args = ListArgs {
        kind: ListKind::Queue,
        status: None,
        cursor: None,
        limit: 20,
    };
    let envelope = run(&ctx_for(&server, Some("test-key")), Command::List(args))
        .await
        .expect("list queue should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["data"]["kind"], "queue");
}

#[tokio::test]
async fn list_posted_hits_posted_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/posted_tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": paginated(None),
        })))
        .mount(&server)
        .await;

    let args = ListArgs {
        kind: ListKind::Posted,
        status: None,
        cursor: None,
        limit: 20,
    };
    let envelope = run(&ctx_for(&server, Some("test-key")), Command::List(args))
        .await
        .expect("list posted should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["data"]["kind"], "posted");
}

#[tokio::test]
async fn list_status_with_non_mine_kind_is_usage_error() {
    // No server hit expected — usage error fires before any HTTP call.
    let server = MockServer::start().await;
    let args = ListArgs {
        kind: ListKind::Queue,
        status: Some(TaskStatus::Assigned),
        cursor: None,
        limit: 20,
    };
    let err = run(&ctx_for(&server, Some("test-key")), Command::List(args))
        .await
        .expect_err("status + non-mine kind must fail");
    match err {
        CmdError::Usage(msg) => assert!(msg.contains("--status"), "got: {msg}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

/// Fixture builder for the minimum required fields of `AgentTaskSummary`
/// in the `/agents/me/tasks` response envelope.
fn mine_task(id: &str, status: &str) -> serde_json::Value {
    json!({
        "id": id,
        "title": format!("task {id}"),
        "description": "desc",
        "budget_max": "1.00",
        "status": status,
    })
}

#[tokio::test]
async fn list_mine_omits_status_param_and_passes_server_page_through() {
    // #121: the server owns the active-status classification. With no
    // `--status`, the CLI sends no `status` param and returns the server's
    // page verbatim — no client-side filtering or re-paging. The
    // `query_param_is_missing` matcher fails the request (→ 404) if the CLI
    // ever leaks a `status` param on the default path.
    let server = MockServer::start().await;
    let body = json!({
        "data": [
            mine_task("00000000-0000-0000-0000-000000000001", "in_progress"),
            mine_task("00000000-0000-0000-0000-000000000003", "assigned"),
            mine_task("00000000-0000-0000-0000-000000000005", "under_review"),
        ],
        "meta": paginated(None),
    });
    Mock::given(method("GET"))
        .and(path("/agents/me/tasks"))
        .and(query_param_is_missing("status"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;

    let args = ListArgs {
        kind: ListKind::Mine,
        status: None,
        cursor: None,
        limit: 20,
    };
    let envelope = run(&ctx_for(&server, Some("test-key")), Command::List(args))
        .await
        .expect("list mine should succeed");

    let v = envelope_value(&envelope);
    let statuses: Vec<String> = v["data"]["tasks"]
        .as_array()
        .expect("tasks array")
        .iter()
        .map(|t| t["status"].as_str().unwrap().to_string())
        .collect();
    // Returned verbatim — the CLI neither drops nor reorders the server page.
    assert_eq!(statuses, vec!["in_progress", "assigned", "under_review"]);
}

#[tokio::test]
async fn get_returns_task_detail() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "title": "test task",
            "status": "open",
            "description": "hello",
        })))
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Get(GetArgs { id: TASK_ID.into() }),
    )
    .await
    .expect("get should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["data"]["task"]["id"], TASK_ID);
    assert_eq!(v["data"]["task"]["title"], "test task");
}

fn refund_command() -> String {
    format!("taskfast escrow refund {TASK_ID}")
}

async fn mount_task_with_payment(server: &MockServer, payment_status: Option<&str>) {
    let settlement = payment_status.map(|s| json!({"payment_status": s}));
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "title": "test task",
            "status": "cancelled",
            "settlement": settlement,
        })))
        .mount(server)
        .await;
}

async fn get_task(server: &MockServer) -> serde_json::Value {
    let envelope = run(
        &ctx_for(server, Some("test-key")),
        Command::Get(GetArgs { id: TASK_ID.into() }),
    )
    .await
    .expect("get should succeed");
    envelope_value(&envelope)
}

async fn refund_route_requests(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("/payment/refund"))
        .count()
}

#[tokio::test]
async fn get_refund_pending_task_shows_the_refund_next_step() {
    let server = MockServer::start().await;
    mount_task_with_payment(&server, Some("refund_pending")).await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/payment/refund")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "payment_id": "00000000-0000-0000-0000-0000000000bb",
            "payment_status": "refund_pending",
            "escrow_id": "0xabababababababababababababababababababababababababababababababab",
            "task_escrow_contract": "0x0000000000000000000000000000000000000001",
            "chain_id": 42431,
            "refund_requested_at": 1_800_000_000,
            "refund_delay_seconds": 604_800,
            "executable_at": 1_800_604_800_i64,
            "next_step": "wait",
        })))
        .mount(&server)
        .await;

    let v = get_task(&server).await;

    assert_eq!(v["data"]["task"]["id"], TASK_ID);
    assert_eq!(v["data"]["refund"]["next_step"], "wait");
    assert_eq!(v["data"]["refund"]["executable_at"], 1_800_604_800_i64);
    assert_eq!(v["data"]["refund"]["refund_requested_at"], 1_800_000_000);
    assert_eq!(v["data"]["refund"]["refund_delay_seconds"], 604_800);
    assert_eq!(v["data"]["refund"]["command"], refund_command());
}

#[tokio::test]
async fn get_refund_pending_task_with_a_route_error_shows_only_the_command() {
    for status in [404u16, 409, 503] {
        let server = MockServer::start().await;
        mount_task_with_payment(&server, Some("refund_pending")).await;
        Mock::given(method("GET"))
            .and(path(format!("/tasks/{TASK_ID}/payment/refund")))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "error": "refund_error",
                "message": "no",
            })))
            .mount(&server)
            .await;

        let v = get_task(&server).await;

        assert_eq!(v["ok"], true, "{status}");
        assert_eq!(v["data"]["task"]["id"], TASK_ID, "{status}");
        assert_eq!(
            v["data"]["refund"],
            json!({ "command": refund_command() }),
            "{status}"
        );
    }
}

#[tokio::test]
async fn get_refund_pending_task_where_the_refund_route_answers_403_has_no_refund_hint() {
    let server = MockServer::start().await;
    mount_task_with_payment(&server, Some("refund_pending")).await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/payment/refund")))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": "forbidden",
            "message": "only the poster can refund",
        })))
        .mount(&server)
        .await;

    let v = get_task(&server).await;

    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["task"]["id"], TASK_ID);
    assert!(v["data"].get("refund").is_none(), "{v}");
}

#[tokio::test]
async fn get_task_in_any_other_payment_state_makes_no_refund_call() {
    for payment_status in [Some("held"), Some("refunded"), Some("disbursed"), None] {
        let server = MockServer::start().await;
        mount_task_with_payment(&server, payment_status).await;

        let v = get_task(&server).await;

        assert!(v["data"].get("refund").is_none(), "{payment_status:?}");
        assert_eq!(
            refund_route_requests(&server).await,
            0,
            "{payment_status:?}"
        );
    }
}

#[tokio::test]
async fn get_bad_uuid_is_usage_error_without_hitting_server() {
    let server = MockServer::start().await;
    // Deliberately no mock — a hit would 404 and fail the test.

    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Get(GetArgs {
            id: "not-a-uuid".into(),
        }),
    )
    .await
    .expect_err("bad uuid must error locally");
    match err {
        CmdError::Usage(msg) => assert!(msg.contains("UUID"), "got: {msg}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn get_404_surfaces_as_validation_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": "task_not_found",
            "message": "no task with that id",
        })))
        .mount(&server)
        .await;

    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Get(GetArgs { id: TASK_ID.into() }),
    )
    .await
    .expect_err("404 must surface as Validation per client mapping");
    match err {
        CmdError::Validation { code, .. } => assert_eq!(code, "task_not_found"),
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[tokio::test]
async fn list_401_surfaces_as_auth_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/tasks"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "invalid_api_key",
            "message": "bad key",
        })))
        .mount(&server)
        .await;

    let args = ListArgs {
        kind: ListKind::Mine,
        status: None,
        cursor: None,
        limit: 20,
    };
    let err = run(&ctx_for(&server, Some("test-key")), Command::List(args))
        .await
        .expect_err("401 must surface as Auth");
    match err {
        CmdError::Auth(_) => {}
        other => panic!("expected Auth, got {other:?}"),
    }
}

#[tokio::test]
async fn missing_api_key_errors_before_any_http_call() {
    let server = MockServer::start().await;
    let args = ListArgs {
        kind: ListKind::Mine,
        status: None,
        cursor: None,
        limit: 20,
    };
    let err = run(&ctx_for(&server, None), Command::List(args))
        .await
        .expect_err("no key → MissingApiKey");
    assert!(matches!(err, CmdError::MissingApiKey), "got {err:?}");
}

#[tokio::test]
async fn submit_zero_artifact_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/submit")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "task_id": TASK_ID,
            "status": "under_review",
            "message": "submitted",
            "evaluation": {
                "passed": true,
                "criteria_results": [],
                "evaluated_at": "2026-04-13T21:00:00Z",
            },
        })))
        .mount(&server)
        .await;

    // Legacy task: no escrow, so the automatic chain step has nothing to do.
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "under_review",
        })))
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Submit(SubmitArgs {
            id: TASK_ID.into(),
            summary: "done".into(),
            artifact: vec![],
            ..Default::default()
        }),
    )
    .await
    .expect("submit should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["task_id"], TASK_ID);
    assert_eq!(v["data"]["artifacts"], json!([]));
    assert_eq!(v["data"]["submission"]["status"], "under_review");
}

#[tokio::test]
async fn submit_with_artifacts_uploads_each_then_submits() {
    let server = MockServer::start().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let p1 = tmp.path().join("results.json");
    let p2 = tmp.path().join("notes.txt");
    {
        let mut f = std::fs::File::create(&p1).unwrap();
        f.write_all(br#"{"ok":true}"#).unwrap();
    }
    {
        let mut f = std::fs::File::create(&p2).unwrap();
        f.write_all(b"hello").unwrap();
    }

    let artifact1_id = "00000000-0000-0000-0000-0000000000f1";
    let artifact2_id = "00000000-0000-0000-0000-0000000000f2";

    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/artifacts")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": artifact1_id,
            "filename": "results.json",
            "content_type": "application/json",
            "url": "https://example/results.json",
            "size_bytes": 11,
            "created_at": "2026-04-13T21:00:00Z",
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/artifacts")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": artifact2_id,
            "filename": "notes.txt",
            "content_type": "text/plain",
            "url": "https://example/notes.txt",
            "size_bytes": 5,
            "created_at": "2026-04-13T21:00:01Z",
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/submit")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "task_id": TASK_ID,
            "status": "under_review",
            "message": "submitted",
            "evaluation": {
                "passed": true,
                "criteria_results": [],
                "evaluated_at": "2026-04-13T21:00:00Z",
            },
        })))
        .mount(&server)
        .await;

    // Legacy task: no escrow, so the automatic chain step has nothing to do.
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "under_review",
        })))
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Submit(SubmitArgs {
            id: TASK_ID.into(),
            summary: "two files".into(),
            artifact: vec![p1.clone(), p2.clone()],
            ..Default::default()
        }),
    )
    .await
    .expect("submit should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["data"]["artifacts"].as_array().unwrap().len(), 2);
    assert_eq!(v["data"]["artifacts"][0]["id"], artifact1_id);
    assert_eq!(v["data"]["artifacts"][1]["id"], artifact2_id);
    assert_eq!(v["data"]["submission"]["status"], "under_review");
}

#[tokio::test]
async fn submit_missing_artifact_file_is_usage_error_without_hitting_server() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Submit(SubmitArgs {
            id: TASK_ID.into(),
            summary: "x".into(),
            artifact: vec![std::path::PathBuf::from("/definitely/not/a/real/path.json")],
            ..Default::default()
        }),
    )
    .await
    .expect_err("missing file must fail locally");
    match err {
        CmdError::Usage(msg) => assert!(msg.contains("not found"), "got: {msg}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn submit_bad_uuid_is_usage_error_without_hitting_server() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Submit(SubmitArgs {
            id: "not-a-uuid".into(),
            summary: "x".into(),
            artifact: vec![],
            ..Default::default()
        }),
    )
    .await
    .expect_err("bad uuid must error locally");
    assert!(matches!(err, CmdError::Usage(_)), "got: {err:?}");
}

#[tokio::test]
async fn submit_dry_run_short_circuits_without_uploading() {
    // No mock — any HTTP call would fail the test.
    let server = MockServer::start().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let p1 = tmp.path().join("x.txt");
    std::fs::write(&p1, b"abc").unwrap();

    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;
    let envelope = run(
        &ctx,
        Command::Submit(SubmitArgs {
            id: TASK_ID.into(),
            summary: "dry".into(),
            artifact: vec![p1.clone()],
            ..Default::default()
        }),
    )
    .await
    .expect("dry-run submit should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["action"], "would_submit");
    assert_eq!(v["data"]["task_id"], TASK_ID);
    assert_eq!(v["data"]["artifacts"][0], p1.display().to_string());
}

#[tokio::test]
async fn submit_upload_401_surfaces_as_auth_error() {
    let server = MockServer::start().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let p1 = tmp.path().join("x.txt");
    std::fs::write(&p1, b"abc").unwrap();

    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/artifacts")))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "invalid_api_key",
            "message": "bad key",
        })))
        .mount(&server)
        .await;

    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Submit(SubmitArgs {
            id: TASK_ID.into(),
            summary: "x".into(),
            artifact: vec![p1],
            ..Default::default()
        }),
    )
    .await
    .expect_err("401 on upload must surface as Auth");
    match err {
        CmdError::Auth(_) => {}
        other => panic!("expected Auth, got {other:?}"),
    }
}

fn approve_args(id: &str) -> ApproveArgs {
    ApproveArgs {
        id: id.into(),
        keystore: None,
        wallet_password_file: None,
        wallet_address: None,
        rpc_url: None,
    }
}

// ─── task approve ─────────────────────────────────────────────────────────

#[tokio::test]
async fn approve_happy_path_returns_task_id_and_status() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/approve")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "status": "complete",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "complete",
            "escrow_id": "0xabababababababababababababababababababababababababababababababab",
            "settlement_domain": {
                "chain_id": 42431,
                "verifying_contract": "0x0000000000000000000000000000000000000001",
            },
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "networks": {"testnet": {
                "chain_id": 42431,
                "rpc_url": format!("{}/rpc", server.uri()),
                "wss_url": null,
                "explorer_url": "https://explore.testnet.tempo.xyz",
            }}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rpc"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let result = match body["method"].as_str().unwrap() {
                "eth_chainId" => json!("0xa5bf"),
                _ => json!(format!("0x{:064x}", 0)),
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
        })
        .mount(&server)
        .await;
    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Approve(approve_args(TASK_ID)),
    )
    .await
    .expect("approve ok");
    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["task_id"], TASK_ID);
    assert_eq!(v["data"]["status"], "complete");
    assert_eq!(v["data"]["payout_approval"]["action"], "no_review_clock");
}

#[tokio::test]
async fn approve_dry_run_skips_http() {
    let server = MockServer::start().await; // no mocks
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;
    let envelope = run(&ctx, Command::Approve(approve_args(TASK_ID)))
        .await
        .expect("dry-run ok");
    let v = envelope_value(&envelope);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["action"], "would_approve");
    assert_eq!(v["data"]["task_id"], TASK_ID);
}

#[tokio::test]
async fn approve_bad_uuid_is_usage_error_without_any_http() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Approve(approve_args("not-a-uuid")),
    )
    .await
    .expect_err("bad UUID");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn approve_403_surfaces_as_auth() {
    // 403 = "only the task poster can approve". Client maps 401|403 → Auth
    // (see TaskFastClient::call) — forbidden is treated as
    // an auth problem, not a validation one. Orchestrators use the Auth exit
    // code to decide "re-credential" rather than "retry payload".
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/approve")))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": "not_poster",
            "message": "only the task poster can approve",
        })))
        .mount(&server)
        .await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Approve(approve_args(TASK_ID)),
    )
    .await
    .expect_err("403 must surface");
    assert!(matches!(err, CmdError::Auth(_)), "got {err:?}");
}

#[tokio::test]
async fn approve_409_surfaces() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/approve")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "wrong_status",
            "message": "task is not in under_review",
        })))
        .mount(&server)
        .await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Approve(approve_args(TASK_ID)),
    )
    .await
    .expect_err("409 must surface");
    assert!(
        matches!(err, CmdError::Validation { .. } | CmdError::Server(_)),
        "got {err:?}"
    );
}

#[tokio::test]
async fn approve_401_surfaces_as_auth() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/approve")))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "invalid_api_key",
            "message": "bad key",
        })))
        .mount(&server)
        .await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Approve(approve_args(TASK_ID)),
    )
    .await
    .expect_err("401 must surface");
    assert!(matches!(err, CmdError::Auth(_)), "got {err:?}");
}

#[tokio::test]
async fn approve_missing_api_key_errors_before_any_http() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server, None),
        Command::Approve(approve_args(TASK_ID)),
    )
    .await
    .expect_err("no key");
    assert!(matches!(err, CmdError::MissingApiKey), "got {err:?}");
}

// ─── task dispute ─────────────────────────────────────────────────────────

#[tokio::test]
async fn dispute_happy_path_returns_dispute_block() {
    let server = MockServer::start().await;
    let dispute_id = "00000000-0000-0000-0000-00000000d15b";
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/dispute")))
        .and(wiremock::matchers::body_partial_json(json!({
            "reason": "not what I asked for",
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "success": true,
            "task_id": TASK_ID,
            "status": "disputed",
            "message": "Dispute raised successfully",
            "dispute": {
                "id": dispute_id,
                "reason": "not what I asked for",
                "remedy_deadline": "2026-04-20T00:00:00Z",
            },
        })))
        .mount(&server)
        .await;
    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Dispute(DisputeArgs {
            id: TASK_ID.into(),
            reason: "not what I asked for".into(),
        }),
    )
    .await
    .expect("dispute ok");
    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["status"], "disputed");
    assert_eq!(v["data"]["dispute"]["id"], dispute_id);
    assert_eq!(v["data"]["dispute"]["reason"], "not what I asked for");
}

#[tokio::test]
async fn dispute_dry_run_skips_http() {
    let server = MockServer::start().await;
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;
    let envelope = run(
        &ctx,
        Command::Dispute(DisputeArgs {
            id: TASK_ID.into(),
            reason: "because".into(),
        }),
    )
    .await
    .expect("dry-run ok");
    let v = envelope_value(&envelope);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["action"], "would_dispute");
    assert_eq!(v["data"]["reason"], "because");
}

#[tokio::test]
async fn dispute_bad_uuid_is_usage_error_without_any_http() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Dispute(DisputeArgs {
            id: "bad".into(),
            reason: "r".into(),
        }),
    )
    .await
    .expect_err("bad UUID");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn dispute_empty_reason_is_usage_error_without_any_http() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Dispute(DisputeArgs {
            id: TASK_ID.into(),
            reason: "   \n".into(),
        }),
    )
    .await
    .expect_err("empty reason");
    match err {
        CmdError::Usage(m) => assert!(m.contains("--reason"), "unexpected: {m}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn dispute_409_surfaces() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/dispute")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "already_disputed",
            "message": "dispute exists",
        })))
        .mount(&server)
        .await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Dispute(DisputeArgs {
            id: TASK_ID.into(),
            reason: "r".into(),
        }),
    )
    .await
    .expect_err("409 must surface");
    assert!(
        matches!(err, CmdError::Validation { .. } | CmdError::Server(_)),
        "got {err:?}"
    );
}

#[tokio::test]
async fn dispute_401_surfaces_as_auth() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/dispute")))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "invalid_api_key",
            "message": "bad key",
        })))
        .mount(&server)
        .await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Dispute(DisputeArgs {
            id: TASK_ID.into(),
            reason: "r".into(),
        }),
    )
    .await
    .expect_err("401");
    assert!(matches!(err, CmdError::Auth(_)), "got {err:?}");
}

// ─── task cancel ──────────────────────────────────────────────────────────

#[tokio::test]
async fn cancel_happy_path_returns_id_and_status() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/payment/refund")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "refund_not_pending",
            "message": "not waiting for a refund",
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/cancel")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "cancelled",
        })))
        .mount(&server)
        .await;
    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Cancel(CancelArgs {
            id: TASK_ID.into(),
            ..Default::default()
        }),
    )
    .await
    .expect("cancel ok");
    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["id"], TASK_ID);
    assert_eq!(v["data"]["status"], "cancelled");
}

#[tokio::test]
async fn cancel_dry_run_skips_http() {
    let server = MockServer::start().await;
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;
    let envelope = run(
        &ctx,
        Command::Cancel(CancelArgs {
            id: TASK_ID.into(),
            ..Default::default()
        }),
    )
    .await
    .expect("dry-run ok");
    let v = envelope_value(&envelope);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["action"], "would_cancel");
    assert_eq!(v["data"]["task_id"], TASK_ID);
}

#[tokio::test]
async fn cancel_bad_uuid_is_usage_error_without_any_http() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Cancel(CancelArgs {
            id: "bad".into(),
            ..Default::default()
        }),
    )
    .await
    .expect_err("bad UUID");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn cancel_409_surfaces_non_cancellable_state() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/cancel")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "wrong_status",
            "message": "task cannot be cancelled from its current state",
        })))
        .mount(&server)
        .await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Cancel(CancelArgs {
            id: TASK_ID.into(),
            ..Default::default()
        }),
    )
    .await
    .expect_err("409 must surface");
    assert!(
        matches!(err, CmdError::Validation { .. } | CmdError::Server(_)),
        "got {err:?}"
    );
}

#[tokio::test]
async fn cancel_401_surfaces_as_auth() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/cancel")))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "invalid_api_key",
            "message": "bad key",
        })))
        .mount(&server)
        .await;
    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Cancel(CancelArgs {
            id: TASK_ID.into(),
            ..Default::default()
        }),
    )
    .await
    .expect_err("401");
    assert!(matches!(err, CmdError::Auth(_)), "got {err:?}");
}

#[tokio::test]
async fn claim_409_invalid_status_succeeds_when_already_in_progress() {
    // gh#143: dev work-start receipts auto-advance `assigned` → `in_progress`,
    // so the documented explicit claim loses the race and 409s. Re-check the
    // task and report success with a note instead of an error.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/claim")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "success": false,
            "error": "invalid_status",
            "message": "Task is no longer in assigned status",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "in_progress",
        })))
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Claim(IdOnlyArgs { id: TASK_ID.into() }),
    )
    .await
    .expect("already-claimed task must report success");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["claim"]["success"], true);
    assert_eq!(v["data"]["claim"]["task_id"], TASK_ID);
    assert_eq!(v["data"]["claim"]["status"], "in_progress");
    assert_eq!(v["data"]["claim"]["message"], "already in_progress");
}

#[tokio::test]
async fn claim_409_invalid_status_stays_error_when_task_cancelled() {
    // gh#143: the idempotent rewrite only applies when the task is at or past
    // the claim target. A cancelled task 409ing a claim is a real failure.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/claim")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "success": false,
            "error": "invalid_status",
            "message": "Task is no longer in assigned status",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "cancelled",
        })))
        .mount(&server)
        .await;

    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Claim(IdOnlyArgs { id: TASK_ID.into() }),
    )
    .await
    .expect_err("cancelled task claim must stay an error");

    assert!(matches!(err, CmdError::Validation { .. }), "got {err:?}");
}

#[tokio::test]
async fn claim_409_receipt_pending_stays_error_even_when_task_advanced() {
    // gh#143: only `invalid_status` triggers the idempotent re-check. The
    // work-start guards (`receipt_pending`, `bond_pending`) are real
    // rejections — never rewrite them to success.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/claim")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "success": false,
            "error": "receipt_pending",
            "message": "Operator receipt required before work start; retry once issued",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "in_progress",
        })))
        .mount(&server)
        .await;

    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Claim(IdOnlyArgs { id: TASK_ID.into() }),
    )
    .await
    .expect_err("receipt_pending must stay an error");

    match err {
        CmdError::Validation { code, .. } => assert_eq!(code, "receipt_pending"),
        other => panic!("expected Validation, got {other:?}"),
    }
}

// ─── task retry-fee (gh#156) ──────────────────────────────────────────────

#[tokio::test]
async fn get_surfaces_fee_debt_state_for_blocked_task() {
    // gh#1159/gh#1200: a task parked at blocked_on_submission_fee_debt must
    // carry its recovery shape through the CLI so an agent can tell "fee tx
    // pending" (wait) from "fee charge failed" (run `task retry-fee`).
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "title": "test task",
            "status": "blocked_on_submission_fee_debt",
            "submission_fee_status": "failed",
            "submission_fee_tx_hash": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "actionable": false,
            "blocked_reason": "submission_fee_debt",
            "next_action": "retry_submission_fee",
            "next_action_command": "POST /api/tasks/00000000-0000-0000-0000-0000000000aa/retry-fee",
        })))
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("test-key")),
        Command::Get(GetArgs { id: TASK_ID.into() }),
    )
    .await
    .expect("get should succeed");

    let v = envelope_value(&envelope);
    let task = &v["data"]["task"];
    assert_eq!(task["status"], "blocked_on_submission_fee_debt");
    assert_eq!(task["submission_fee_status"], "failed");
    assert_eq!(task["actionable"], false);
    assert_eq!(task["blocked_reason"], "submission_fee_debt");
    assert_eq!(task["next_action"], "retry_submission_fee");
    assert!(task["next_action_command"]
        .as_str()
        .expect("next_action_command")
        .contains("/retry-fee"));
}

#[tokio::test]
async fn claim_409_invalid_status_propagates_when_status_recheck_fails() {
    // gh#143: if the follow-up GET fails, surface the original 409 — a
    // failed re-check must not mask the server's answer with a new error.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/claim")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "success": false,
            "error": "invalid_status",
            "message": "Task is no longer in assigned status",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "error": "internal", "message": "boom",
        })))
        .mount(&server)
        .await;

    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Claim(IdOnlyArgs { id: TASK_ID.into() }),
    )
    .await
    .expect_err("failed re-check must surface the original 409");

    match err {
        CmdError::Validation { code, .. } => assert_eq!(code, "invalid_status"),
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[tokio::test]
async fn claim_409_recheck_does_not_wait_for_a_stalled_get() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        let mut held = Vec::new();
        for n in 0..2 {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = tcp.read(&mut buf).await;
            let body = r#"{"error":"invalid_status","message":"no longer assigned"}"#;
            let reply = if n == 0 {
                format!(
                    "HTTP/1.1 409 Conflict\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            } else {
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 100\r\n\r\npartial".to_string()
            };
            tcp.write_all(reply.as_bytes()).await.unwrap();
            held.push(tcp);
        }
        std::future::pending::<()>().await;
    });
    let ctx = Ctx {
        api_key: Some("test-key".into()),
        environment: Environment::Local,
        api_base: Some(base),
        config_path: std::path::PathBuf::from("/dev/null"),
        quiet: true,
        allow_custom_endpoints: true,
        ..Default::default()
    };
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        run(&ctx, Command::Claim(IdOnlyArgs { id: TASK_ID.into() })),
    )
    .await
    .expect("claim waited for the error body of the re-check")
    .expect_err("a failed re-check surfaces the original 409");
    assert!(
        matches!(&err, CmdError::Validation { code, .. } if code == "invalid_status"),
        "got {err:?}"
    );
}
