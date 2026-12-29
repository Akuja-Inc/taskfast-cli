// SPDX-License-Identifier: MIT
//! End-to-end tests for `taskfast task` read path (list + get).
//!
//! Each test stands up a wiremock server, drives `cmd::task::run`
//! directly, and asserts on the JSON envelope shape.

use std::io::Write;

use serde_json::{json, Value};
use wiremock::matchers::{body_json, header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockBuilder, MockServer, Request, ResponseTemplate};

use taskfast_cli::cmd::task::{
    run, ApproveArgs, BidsArgs, CancelArgs, Command, DisputeArgs, EditArgs, GetArgs, IdOnlyArgs,
    ListArgs, ListKind, SubmitArgs, TaskStatus,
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
    let args: Vec<_> = ["task", "bids"]
        .into_iter()
        .chain(args.iter().copied())
        .collect();
    run_cli(server, &args).await
}

async fn run_cli(server: &MockServer, args: &[&str]) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    run_cli_at(&server.uri(), args, home.path()).await
}

async fn run_cli_at(base: &str, args: &[&str], home: &std::path::Path) -> std::process::Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
    command
        .current_dir(home)
        .env_clear()
        .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
        .args(["--api-base", base, "--api-key", "test-key"])
        .stdin(std::process::Stdio::null())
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

fn empty_bid_meta() -> Value {
    json!({"has_more": false, "next_cursor": null, "total_count": 0,
        "open_count": 0, "arrived_since_first_page": 0})
}

fn order_meta(order: &str, sort: &str, held: bool, count: u64) -> Value {
    json!({"has_more": false, "next_cursor": null, "total_count": count,
        "open_count": count, "arrived_since_first_page": 0,
        "bid_order": order, "sort": sort, "bids_held_back": held, "bidding_closes_at": null})
}

fn ordered_bid(
    id: &str,
    price: &str,
    order_price: &str,
    trust: Option<&str>,
    fallback: Option<&str>,
) -> Value {
    let mut bid = bid_entry(id, price);
    bid["order_price"] = json!(order_price);
    bid["trust_score"] = json!(trust);
    bid["trust_score_fallback"] = json!(fallback);
    bid
}

fn unqueried_bids() -> MockBuilder {
    bids_request().and(|r: &Request| r.url.query().is_none() && r.body.is_empty())
}

async fn mock_bid_page(mock: MockBuilder, server: &MockServer, bids: &Value, meta: &Value) {
    mock.respond_with(
        ResponseTemplate::new(200).set_body_json(json!({"data": bids, "meta": meta})),
    )
    .expect(1)
    .mount(server)
    .await;
}

#[tokio::test]
async fn task_bids_legacy_hold_is_unknown() {
    let legacy = empty_bid_meta();
    let mut order_only = legacy.clone();
    order_only["bid_order"] = json!("medium");
    order_only["sort"] = json!("task");
    for meta in [legacy, order_only, order_meta("medium", "task", false, 0)] {
        let server = MockServer::start().await;
        unqueried_bids()
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": [], "meta": meta})),
            )
            .expect(2)
            .mount(&server)
            .await;
        let output = run_task_bids_binary(&server, &[TASK_ID]).await;
        let library = run_library_bids(&server).await.unwrap();
        let expected = json!({"task_id": TASK_ID, "bids": [], "meta": meta});
        assert_eq!(bid_binary_success(&output)["data"], expected);
        assert_eq!(envelope_value(&library)["data"], expected);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

async fn run_library_bids(server: &MockServer) -> Result<Envelope, CmdError> {
    run(
        &ctx_for(server, Some("test-key")),
        Command::Bids(BidsArgs {
            id: TASK_ID.into(),
            cursor: None,
            limit: 0,
        }),
    )
    .await
}

#[tokio::test]
async fn task_bids_rejects_duplicate_known_fields() {
    let meta = empty_bid_meta();
    let mut entry = bid_entry(BID_ID, "91.2500").to_string();
    entry.insert_str(1, &format!(r#""id":"{SECOND_BID_ID}","#));
    for (body, field) in [
        (
            format!(r#"{{"data":[],"meta":{meta},"meta":{meta}}}"#),
            "meta",
        ),
        (
            r#"{"data":[],"meta":{"bids_held_back":true,"bids_held_back":false}}"#.to_owned(),
            "bids_held_back",
        ),
        (format!(r#"{{"data":[{entry}],"meta":{meta}}}"#), "id"),
    ] {
        let server = MockServer::start().await;
        unqueried_bids()
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .expect(2)
            .mount(&server)
            .await;
        let output = run_task_bids_binary(&server, &[TASK_ID]).await;
        let expected = format!("duplicate field `{field}`");
        assert!(edit_error(&output, 6, "decode").contains(&expected));
        assert!(
            matches!(run_library_bids(&server).await, Err(CmdError::Decode(msg)) if msg.contains(&expected))
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn task_bids_rejects_malformed_hold() {
    for flag in [
        None,
        Some(json!(true)),
        Some(Value::Null),
        Some(json!("false")),
    ] {
        let server = MockServer::start().await;
        let mut meta = empty_bid_meta();
        if let Some(flag) = &flag {
            meta["bids_held_back"] = flag.clone();
            meta["bidding_closes_at"] = json!("2026-12-27T23:08:15Z");
        }
        unqueried_bids()
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": [], "meta": meta})),
            )
            .expect(2)
            .mount(&server)
            .await;
        let output = run_task_bids_binary(&server, &[TASK_ID]).await;
        let public_result = run_library_bids(&server).await;
        if flag.as_ref().is_some_and(|flag| !flag.is_boolean()) {
            assert_eq!(
                output.status.code(),
                Some(6),
                "{flag:?}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(envelope["ok"], false);
            assert_eq!(envelope["error"]["code"], "decode");
            assert!(envelope["error"]["message"]
                .as_str()
                .unwrap()
                .contains("expected a boolean"));
            assert!(envelope.get("data").is_none());
            assert!(
                matches!(public_result, Err(CmdError::Decode(error)) if error.contains("expected a boolean"))
            );
        } else {
            let expected = json!({"task_id": TASK_ID, "bids": [], "meta": meta});
            assert_eq!(bid_binary_success(&output)["data"], expected);
            assert_eq!(envelope_value(&public_result.unwrap())["data"], expected);
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn task_bids_price_override_preserves_task_order_facts() {
    let server = MockServer::start().await;
    let meta = order_meta("medium", "price", false, 2);
    let bids = json!([
        ordered_bid(BID_ID, "100.0000", "150.0000", Some("0"), None),
        ordered_bid(SECOND_BID_ID, "100.0000", "125.0000", None, Some("50")),
    ]);
    mock_bid_page(
        bids_request().and(|r: &Request| r.url.query() == Some("sort=price") && r.body.is_empty()),
        &server,
        &bids,
        &meta,
    )
    .await;
    let output = run_task_bids_binary(&server, &[TASK_ID, "--sort", "price"]).await;
    assert_eq!(
        bid_binary_success(&output)["data"],
        json!({"task_id": TASK_ID, "bids": bids, "meta": meta})
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

fn task_request(verb: &str, suffix: &str) -> MockBuilder {
    Mock::given(method(verb))
        .and(path(format!("/tasks/{TASK_ID}{suffix}")))
        .and(header("x-api-key", "test-key"))
        .and(header("accept", "application/json"))
        .and(header("api-version", "1.0.0"))
        .and(|r: &Request| r.url.query().is_none())
}

fn exact_edit(patch: Value) -> MockBuilder {
    task_request("PATCH", "")
        .and(header("content-type", "application/json"))
        .and(move |r: &Request| r.body_json::<Value>().ok().as_ref() == Some(&patch))
}

fn exact_order_put(order: &str) -> MockBuilder {
    task_request("PUT", "/bid_order")
        .and(header("content-type", "application/json"))
        .and(wiremock::matchers::body_json(json!({"bid_order": order})))
}

#[tokio::test]
async fn poster_edits_bid_order_and_reads_released_bids() {
    let server = MockServer::start().await;
    let detail = json!({"id": TASK_ID, "title": "Same task", "status": "open",
        "current_revision": 3, "bid_order": "strong"});
    exact_order_put("strong")
        .respond_with(ResponseTemplate::new(200).set_body_json(&detail))
        .expect(1)
        .mount(&server)
        .await;
    let output = run_cli(&server, &["task", "edit", TASK_ID, "--bid-order", "strong"]).await;
    assert_eq!(bid_binary_success(&output)["data"]["task"], detail);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].method.to_string(), "PUT");
    task_request("GET", "")
        .and(|r: &Request| r.body.is_empty())
        .respond_with(ResponseTemplate::new(200).set_body_json(&detail))
        .expect(1)
        .mount(&server)
        .await;
    let output = run_cli(&server, &["task", "get", TASK_ID]).await;
    assert_eq!(bid_binary_success(&output)["data"]["task"], detail);

    let held = order_meta("strong", "task", true, 0);
    let first = unqueried_bids()
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [], "meta": held})))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let output = run_task_bids_binary(&server, &[TASK_ID]).await;
    assert_eq!(
        bid_binary_success(&output)["data"],
        json!({"task_id": TASK_ID, "bids": [], "meta": held})
    );
    drop(first);

    let released = order_meta("strong", "task", false, 2);
    let bids = json!([
        ordered_bid(BID_ID, "125.0000", "125.0000", Some("100"), None),
        ordered_bid(SECOND_BID_ID, "100.0000", "150.0000", None, Some("50")),
    ]);
    mock_bid_page(unqueried_bids(), &server, &bids, &released).await;
    let output = run_task_bids_binary(&server, &[TASK_ID]).await;
    assert_eq!(
        bid_binary_success(&output)["data"],
        json!({"task_id": TASK_ID, "bids": bids, "meta": released})
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn rollback_order_edit_never_patches_legacy_writer() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    for extra in [&[][..], &["--title", "New"][..]] {
        let server = MockServer::start().await;
        task_request("GET", "")
            .and(|r: &Request| r.body.is_empty())
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": TASK_ID, "status": "open", "title": "Old", "bid_order": "medium",
            })))
            .mount(&server)
            .await;
        let withdrawn = Arc::new(AtomicBool::new(false));
        let legacy_writer = withdrawn.clone();
        let mut legacy_patch = json!({"bid_order": "strong"});
        if !extra.is_empty() {
            legacy_patch["title"] = json!("New");
        }
        exact_edit(legacy_patch)
            .respond_with(move |_: &Request| {
                legacy_writer.store(true, Ordering::SeqCst);
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": TASK_ID, "status": "pending_evaluation"}))
            })
            .mount(&server)
            .await;
        exact_order_put("strong")
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let args: Vec<_> = ["task", "edit", TASK_ID, "--bid-order", "strong"]
            .into_iter()
            .chain(extra.iter().copied())
            .collect();
        let output = run_cli(&server, &args).await;
        let requests = server.received_requests().await.unwrap();
        assert!(
            !withdrawn.load(Ordering::SeqCst),
            "legacy PATCH withdrew bids: {requests:?}"
        );
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!(requests[0].method.to_string(), "PUT", "{requests:?}");
        assert_eq!(
            requests[0].url.path(),
            format!("/tasks/{TASK_ID}/bid_order")
        );
        assert_eq!(output.status.code(), Some(7));
        let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["error"]["code"], "validation");
        let message = envelope["error"]["message"].as_str().unwrap();
        for phrase in [
            "task was not found",
            "does not support bid order",
            "nothing was changed",
        ] {
            assert!(message.contains(phrase), "{message}");
        }
    }
}

#[tokio::test]
async fn bid_order_rejects_unknown_choices_before_http() {
    let server = MockServer::start().await;
    for flags in [
        &["task", "edit", TASK_ID, "--bid-order", "heavy"][..],
        &[
            "post",
            "--title",
            "Task",
            "--description",
            "Work",
            "--pickup-deadline-hours",
            "24",
            "--wallet-address",
            "0x00000000000000000000000000000000000000aa",
            "--bid-order",
            "heavy",
        ],
    ] {
        let output = run_cli(&server, flags).await;
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("invalid value")
                && stderr.contains("heavy")
                && stderr.contains("--bid-order"),
            "{stderr}"
        );
    }
    for order in ["price_only", "light", "medium", "strong"] {
        let output = run_cli(
            &server,
            &["--dry-run", "task", "edit", TASK_ID, "--bid-order", order],
        )
        .await;
        assert_eq!(
            bid_binary_success(&output)["data"]["put"],
            json!({"bid_order": order})
        );
    }
    let ctx = ctx_for(&server, Some("test-key"));
    let edit = EditArgs {
        id: TASK_ID.into(),
        title: Some("New".into()),
        description: None,
        budget_max: None,
        review_window_hours: None,
        remedy_window_hours: None,
    };
    let null = taskfast_client::api::types::BidOrderInput(None);
    let result = taskfast_cli::cmd::task::edit_with_bid_order(&ctx, edit, Some(null.clone())).await;
    assert!(matches!(result, Err(CmdError::Usage(ref message)) if message.contains("--bid-order")));
    let post = taskfast_cli::cmd::post::Args {
        title: "Test task".into(),
        description: "Task description".into(),
        budget: Some("1.00".into()),
        capabilities: vec![],
        criteria: vec![],
        criteria_file: None,
        pickup_deadline_hours: 24,
        execution_deadline: None,
        venue: None,
        wallet_address: Some("0x00000000000000000000000000000000000000aa".into()),
        keystore: None,
        wallet_password_file: None,
        rpc_url: None,
        yes: false,
    };
    let result = taskfast_cli::cmd::post::run_with_bid_order(&ctx, post, Some(null)).await;
    assert!(matches!(result, Err(CmdError::Usage(ref message)) if message.contains("--bid-order")));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn task_edit_distinguishes_omitted_order_and_dry_run() {
    let server = MockServer::start().await;
    let edited =
        json!({"task": {"id": TASK_ID, "title": "New", "status": "open", "bid_order": "light"}});
    exact_edit(json!({"title": "New"}))
        .respond_with(ResponseTemplate::new(200).set_body_json(&edited["task"]))
        .expect(2)
        .mount(&server)
        .await;
    let output = run_cli(&server, &["task", "edit", TASK_ID, "--title", "New"]).await;
    assert_eq!(bid_binary_success(&output)["data"], edited);
    let mut ctx = ctx_for(&server, Some("test-key"));
    let result = run(&ctx, Command::Edit(task_edit_args(Some("New"))))
        .await
        .unwrap();
    assert_eq!(envelope_value(&result)["data"], edited);
    let preview = json!({"task_id": TASK_ID, "action": "would_edit", "patch": {"title": "New"}});
    let output = run_cli(
        &server,
        &["--dry-run", "task", "edit", TASK_ID, "--title", "New"],
    )
    .await;
    assert_eq!(bid_binary_success(&output)["data"], preview);
    ctx.dry_run = true;
    let result = run(&ctx, Command::Edit(task_edit_args(Some("New"))))
        .await
        .unwrap();
    assert_eq!(envelope_value(&result)["data"], preview);
    for with_content in [false, true] {
        let mut args = vec![
            "--dry-run",
            "task",
            "edit",
            TASK_ID,
            "--bid-order",
            "price_only",
        ];
        let mut expected =
            json!({"task_id": TASK_ID, "action": "would_edit", "put": {"bid_order": "price_only"}});
        if with_content {
            args.extend(["--title", "New"]);
            expected["patch"] = json!({"title": "New"});
        }
        assert_eq!(
            bid_binary_success(&run_cli(&server, &args).await)["data"],
            expected
        );
    }
    let output = run_cli(&server, &["task", "edit", TASK_ID]).await;
    assert_eq!(output.status.code(), Some(2));
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["error"]["code"], "usage");
    ctx.dry_run = false;
    let error = run(&ctx, Command::Edit(task_edit_args(None)))
        .await
        .unwrap_err();
    assert!(matches!(error, CmdError::Usage(ref message) if !message.contains("--bid-order")));
    assert!(!envelope["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--bid-order"));
    let requests = server.received_requests().await.unwrap();
    let methods: Vec<_> = requests.iter().map(|r| r.method.to_string()).collect();
    assert_eq!(methods, ["PATCH", "PATCH"]);
}

fn task_edit_args(title: Option<&str>) -> EditArgs {
    EditArgs {
        id: TASK_ID.into(),
        title: title.map(str::to_owned),
        description: None,
        budget_max: None,
        review_window_hours: None,
        remedy_window_hours: None,
    }
}

const MIXED_EDIT: &[&str] = &[
    "task",
    "edit",
    TASK_ID,
    "--bid-order",
    "strong",
    "--title",
    "New",
];

fn edit_error(output: &std::process::Output, exit: i32, code: &str) -> String {
    assert_eq!(
        output.status.code(),
        Some(exit),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"]["code"], code);
    envelope["error"]["message"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn order_put_refusals_never_send_content() {
    for (status, err, exit, code) in [
        (401, Some("unauthorized"), 3, "auth"),
        (403, Some("forbidden"), 3, "auth"),
        (404, None, 7, "validation"),
        (404, Some("not_found"), 7, "validation"),
        (409, Some("edit_locked"), 7, "validation"),
        (422, Some("validation_error"), 7, "validation"),
    ] {
        let server = MockServer::start().await;
        let mut reply = ResponseTemplate::new(status);
        if let Some(err) = err {
            reply =
                reply.set_body_json(json!({"error": err, "message": format!("refused: {err}")}));
        }
        exact_order_put("light")
            .respond_with(reply)
            .expect(1)
            .mount(&server)
            .await;
        let output = run_cli(
            &server,
            &[
                "task",
                "edit",
                TASK_ID,
                "--bid-order",
                "light",
                "--title",
                "New",
            ],
        )
        .await;
        let message = edit_error(&output, exit, code);
        for phrase in [
            "task was not found",
            "does not support bid order",
            "nothing was changed",
        ] {
            assert_eq!(message.contains(phrase), status == 404, "{message}");
        }
        if status != 404 {
            assert!(message.contains(err.unwrap()), "{message}");
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn mixed_edit_puts_order_then_patches_only_content() {
    let server = MockServer::start().await;
    let mut detail =
        json!({"id": TASK_ID, "title": "Old", "status": "open", "bid_order": "price_only"});
    exact_order_put("price_only")
        .respond_with(ResponseTemplate::new(200).set_body_json(&detail))
        .expect(1)
        .mount(&server)
        .await;
    detail["title"] = json!("New");
    exact_edit(json!({"title": "New"}))
        .respond_with(ResponseTemplate::new(200).set_body_json(&detail))
        .expect(1)
        .mount(&server)
        .await;
    let output = run_cli(
        &server,
        &[
            "task",
            "edit",
            TASK_ID,
            "--bid-order",
            "price_only",
            "--title",
            "New",
        ],
    )
    .await;
    assert_eq!(bid_binary_success(&output)["data"]["task"], detail);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|r| r.method.as_str())
            .collect::<Vec<_>>(),
        ["PUT", "PATCH"]
    );
}

#[tokio::test]
async fn mixed_edit_reports_partial_success() {
    let order_set = json!({"id": TASK_ID, "bid_order": "strong"});
    for (reply, exit, code, outcome) in [
        (
            ResponseTemplate::new(409)
                .set_body_json(json!({"error": "edit_locked", "message": "locked"})),
            7,
            "validation",
            "server rejected the content edit",
        ),
        (
            ResponseTemplate::new(200).set_body_string("{"),
            6,
            "decode",
            "content edit outcome is unknown",
        ),
        (
            ResponseTemplate::new(503).set_body_json(json!({"error": "try_later"})),
            6,
            "server",
            "content edit outcome is unknown",
        ),
    ] {
        for quiet in [false, true] {
            let server = MockServer::start().await;
            exact_order_put("strong")
                .respond_with(ResponseTemplate::new(200).set_body_json(&order_set))
                .expect(1)
                .mount(&server)
                .await;
            exact_edit(json!({"title": "New"}))
                .respond_with(reply.clone())
                .expect(1)
                .mount(&server)
                .await;
            let output = run_cli(&server, &mixed_edit_argv(quiet)).await;
            let message = edit_failure_message(&output, quiet, exit, code);
            assert!(
                message.contains("bid order was set to strong") && message.contains(outcome),
                "{message}"
            );
            if code == "validation" && !quiet {
                assert!(message.contains("edit_locked"), "{message}");
            }
            let requests = server.received_requests().await.unwrap();
            assert_eq!(
                requests
                    .iter()
                    .map(|r| r.method.as_str())
                    .collect::<Vec<_>>(),
                ["PUT", "PATCH"]
            );
        }
    }
    use taskfast_cli::cmd::task::{edit_with_bid_order, edit_with_bid_order_detailed};
    use taskfast_client::api::types::{BidOrderInput, BidOrderInputInner};
    let mut rate_limit_errors = Vec::new();
    for (body, cause) in [
        (json!({"error": "rate_limited"}), "rate limited"),
        (
            json!({"error": "velocity_limit", "message": "Daily task limit reached"}),
            "Daily task limit reached",
        ),
    ] {
        for mode in ["cli", "legacy", "detailed"] {
            let server = MockServer::start().await;
            exact_order_put("strong")
                .respond_with(ResponseTemplate::new(200).set_body_json(&order_set))
                .expect(1)
                .mount(&server)
                .await;
            exact_edit(json!({"title": "New"}))
                .respond_with(
                    ResponseTemplate::new(429)
                        .insert_header("Retry-After", "17")
                        .set_body_json(&body),
                )
                .expect(1)
                .mount(&server)
                .await;
            if matches!(mode, "legacy" | "detailed") {
                let ctx = ctx_for(&server, Some("test-key"));
                let args = task_edit_args(Some("New"));
                let order = Some(BidOrderInput(Some(BidOrderInputInner::Strong)));
                let err = if mode == "detailed" {
                    let detailed = edit_with_bid_order_detailed(&ctx, args, order)
                        .await
                        .unwrap_err();
                    assert_eq!(
                        detailed.confirmed_bid_order,
                        Some(BidOrderInputInner::Strong)
                    );
                    let notice = detailed.partial_notice().unwrap();
                    assert!(
                        notice.contains("bid order was set to strong")
                            && notice.contains("text was not changed"),
                        "{notice}"
                    );
                    detailed.source
                } else {
                    edit_with_bid_order(&ctx, args, order).await.unwrap_err()
                };
                assert_eq!(err.exit_code(), taskfast_cli::exit::ExitCode::RateLimited);
                assert_eq!(err.code(), "rate_limited");
                assert_eq!(err.retry_after(), Some(std::time::Duration::from_secs(17)));
                let correct_variant = if body["error"] == "velocity_limit" {
                    matches!(&err, CmdError::DailyLimit { message, retry_after: Some(wait) }
                        if message == cause && wait.as_secs() == 17)
                } else {
                    matches!(&err, CmdError::RateLimited { retry_after } if retry_after.as_secs() == 17)
                };
                rate_limit_errors.push((correct_variant, format!("{err:?}")));
                assert!(err.recovery().is_none());
            } else {
                let output = run_cli(&server, MIXED_EDIT).await;
                let message = edit_error(&output, 4, "rate_limited");
                let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(envelope["error"]["retry_after_seconds"], 17);
                assert!(envelope["error"].get("partial").is_none());
                assert!(
                    message.contains(cause)
                        && message.contains("bid order was set to strong")
                        && message.contains("server rejected the content edit"),
                    "{message}"
                );
            }
            let requests = server.received_requests().await.unwrap();
            assert_eq!(
                requests
                    .iter()
                    .map(|r| r.method.as_str())
                    .collect::<Vec<_>>(),
                ["PUT", "PATCH"],
                "{requests:?}"
            );
        }
    }
    assert!(
        rate_limit_errors.iter().all(|(ok, _)| *ok),
        "existing Rust edit returned the wrong 429 variants: {rate_limit_errors:?}"
    );

    for reply in [None, Some(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{".as_slice())] {
        for quiet in [false, true] {
            let output = mixed_edit_bad_reply(Some(order_set.clone()), reply, quiet).await;
            let message = edit_failure_message(&output, quiet, 6, "network");
            assert!(message.contains("bid order was set to strong")
                && message.contains("content edit outcome is unknown"), "{message}");
            assert!(!message.contains("text was not changed"), "{message}");
        }
    }
}

fn mixed_edit_argv(quiet: bool) -> Vec<&'static str> {
    let mut args = Vec::new();
    if quiet {
        args.push("--quiet");
    }
    args.extend_from_slice(MIXED_EDIT);
    args
}

fn edit_failure_message(
    output: &std::process::Output,
    quiet: bool,
    exit: i32,
    code: &str,
) -> String {
    if quiet {
        assert_eq!(output.status.code(), Some(exit), "{output:?}");
        assert_eq!(output.stdout.len(), 0, "{output:?}");
        let message = String::from_utf8(output.stderr.clone()).unwrap();
        assert_eq!(message.lines().count(), 1, "{message}");
        message
    } else {
        let message = edit_error(output, exit, code);
        let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(envelope["error"].get("partial").is_none());
        message
    }
}

#[tokio::test]
async fn quiet_mixed_edit_reports_only_confirmed_orders() {
    let mut notices = Vec::new();
    for (status, error, exit) in [
        (429, "rate_limited", 4),
        (429, "velocity_limit", 4),
        (409, "edit_locked", 7),
    ] {
        for order_confirmed in [true, false] {
            let server = MockServer::start().await;
            let refusal = ResponseTemplate::new(status)
                .insert_header("Retry-After", "17")
                .set_body_json(json!({"error": error, "message": "refused"}));
            let put_reply = if order_confirmed {
                exact_edit(json!({"title": "New"}))
                    .respond_with(refusal)
                    .expect(1)
                    .mount(&server)
                    .await;
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": TASK_ID, "bid_order": "strong"}))
            } else {
                refusal
            };
            exact_order_put("strong")
                .respond_with(put_reply)
                .expect(1)
                .mount(&server)
                .await;
            let output = run_cli(&server, &mixed_edit_argv(true)).await;
            assert_eq!(output.status.code(), Some(exit), "{output:?}");
            assert_eq!(output.stdout.len(), 0, "{output:?}");
            let requests = server.received_requests().await.unwrap();
            let expected = if order_confirmed {
                &["PUT", "PATCH"][..]
            } else {
                &["PUT"][..]
            };
            assert_eq!(
                requests
                    .iter()
                    .map(|r| r.method.as_str())
                    .collect::<Vec<_>>(),
                expected,
                "{requests:?}"
            );
            notices.push((
                error,
                order_confirmed,
                String::from_utf8(output.stderr).unwrap(),
            ));
        }
    }
    assert!(
        notices.iter().all(|(_, order_confirmed, stderr)| {
            if *order_confirmed {
                stderr.lines().count() == 1
                    && stderr.contains("bid order was set to strong")
                    && stderr.contains("text was not changed")
            } else {
                stderr.is_empty()
            }
        }),
        "quiet output hid the confirmed order: {notices:?}"
    );
}

#[tokio::test]
async fn unconfirmed_put_stops_mixed_edit() {
    for (reply, code) in [
        (
            ResponseTemplate::new(200).set_body_json(json!({"id": TASK_ID})),
            "server",
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({"id": TASK_ID, "bid_order": "medium"})),
            "server",
        ),
        (ResponseTemplate::new(200).set_body_string("{"), "decode"),
    ] {
        let server = MockServer::start().await;
        exact_order_put("strong")
            .respond_with(reply)
            .expect(1)
            .mount(&server)
            .await;
        let message = edit_error(&run_cli(&server, MIXED_EDIT).await, 6, code);
        assert!(!message.contains("nothing was changed"), "{message}");
        if code == "server" {
            assert!(message.contains("bid order write unconfirmed"), "{message}");
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
    for (id, observed) in [(None, "missing"), (Some(BID_ID), BID_ID)] {
        for args in [MIXED_EDIT, &MIXED_EDIT[..5]] {
            let server = MockServer::start().await;
            let mut answer = json!({"bid_order": "strong"});
            if let Some(id) = id {
                answer["id"] = json!(id);
            }
            exact_order_put("strong")
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .expect(1)
                .mount(&server)
                .await;
            exact_edit(json!({"title": "New"}))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": TASK_ID, "bid_order": "strong", "title": "New",
                })))
                .mount(&server)
                .await;
            let output = run_cli(&server, args).await;
            let requests = server.received_requests().await.unwrap();
            assert_eq!(
                requests.len(),
                1,
                "PUT did not confirm task ID: {requests:?}"
            );
            let message = edit_error(&output, 6, "server");
            for phrase in ["bid order write unconfirmed", "task ID", TASK_ID, observed] {
                assert!(message.contains(phrase), "{message}");
            }
            assert!(!message.contains("nothing was changed"), "{message}");
        }
    }
    let message = edit_error(&mixed_edit_bad_reply(None, None, false).await, 6, "network");
    assert!(!message.contains("nothing was changed"), "{message}");
}

async fn mixed_edit_bad_reply(
    put_reply: Option<Value>,
    patch_reply: Option<&'static [u8]>,
    quiet: bool,
) -> std::process::Output {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let has_patch = put_reply.is_some();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let peer = tokio::spawn(async move {
        let mut put_reply = put_reply;
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut head = String::new();
            loop {
                assert_ne!(reader.read_line(&mut head).await.unwrap(), 0);
                if head.ends_with("\r\n\r\n") {
                    break;
                }
            }
            let lower = head.to_ascii_lowercase();
            let size = lower
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .map_or(0, |size| size.parse().unwrap());
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes).await.unwrap();
            tx.send((head, bytes)).unwrap();
            if let Some(reply) = put_reply.take() {
                let reply = reply.to_string();
                reader.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).as_bytes()).await.unwrap();
            } else if let Some(reply) = patch_reply {
                reader.get_mut().write_all(reply).await.unwrap();
            }
        }
    });
    let home = tempfile::tempdir().unwrap();
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_cli_at(&base, &mixed_edit_argv(quiet), home.path()),
    )
    .await
    .unwrap();
    peer.abort();
    assert!(peer.await.unwrap_err().is_cancelled());
    let mut requests = vec![(
        format!("PUT /tasks/{TASK_ID}/bid_order HTTP/1.1"),
        json!({"bid_order": "strong"}),
    )];
    if has_patch {
        requests.push((
            format!("PATCH /tasks/{TASK_ID} HTTP/1.1"),
            json!({"title": "New"}),
        ));
    }
    for (line, body) in requests {
        let (head, bytes) = rx.try_recv().unwrap();
        assert_eq!(head.lines().next(), Some(line.as_str()));
        for header in [
            "x-api-key: test-key",
            "api-version: 1.0.0",
            "accept: application/json",
            "content-type: application/json",
        ] {
            assert!(
                head.lines().any(|line| line.eq_ignore_ascii_case(header)),
                "{head}"
            );
        }
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), body);
    }
    assert!(rx.try_recv().is_err());
    output
}

#[tokio::test]
async fn task_cancel_during_hold_needs_no_bid_read_or_prompt() {
    let server = MockServer::start().await;
    let held = order_meta("medium", "task", true, 0);
    mock_bid_page(unqueried_bids(), &server, &json!([]), &held).await;
    task_request("POST", "/cancel")
        .and(|r: &Request| r.body.is_empty())
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": TASK_ID, "status": "cancelled"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    task_request("GET", "/payment/refund")
        .and(|r: &Request| r.body.is_empty())
        .respond_with(ResponseTemplate::new(409).set_body_json(
            json!({"error": "refund_not_pending", "message": "not waiting for a refund"}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let output = run_task_bids_binary(&server, &[TASK_ID]).await;
    assert_eq!(bid_binary_success(&output)["data"]["meta"], held);
    let output = run_cli(&server, &["task", "cancel", TASK_ID]).await;
    assert_eq!(bid_binary_success(&output)["data"]["status"], "cancelled");
    let transcript = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .to_lowercase();
    assert!(
        !transcript.contains("confirm") && !transcript.contains("[y/n]"),
        "{transcript}"
    );
    let requests = server.received_requests().await.unwrap();
    let actual: Vec<_> = requests
        .iter()
        .map(|r| (r.method.to_string(), r.url.path().to_string()))
        .collect();
    assert_eq!(
        actual,
        [
            ("GET".into(), format!("/tasks/{TASK_ID}/bids")),
            ("POST".into(), format!("/tasks/{TASK_ID}/cancel")),
            ("GET".into(), format!("/tasks/{TASK_ID}/payment/refund"))
        ]
    );
}

#[tokio::test]
async fn bid_order_help_and_poster_guide_match() {
    let server = MockServer::start().await;
    let guide = include_str!("../skills/taskfast-agent/reference/POSTER.md");
    let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |path| std::fs::read_to_string(docs.join(path)).unwrap();
    assert_eq!(guide, read("skills/taskfast-agent/reference/POSTER.md"));
    let task_wiki = read("wiki/Commands-Task.md");
    let post_wiki = read("wiki/Commands-Post.md");
    let loop_wiki = read("wiki/Agent-Poster-Loop.md");
    for text in [guide, &task_wiki, &loop_wiki] {
        let put = text.find("`PUT` first").unwrap();
        assert!(text[put..].contains("content `PATCH`"));
        assert!(
            text[put..].contains("withdraws pending bids")
                || text[put..].contains("withdraw pending bids")
        );
        assert!(
            text[put..].contains("partial success") && text[put..].contains("outcome is unknown")
        );
    }
    for text in [guide, &post_wiki, &loop_wiki] {
        for phrase in [
            "unused draft",
            "sends no fee",
            "`message` explains a blocked task, an absent or invalid fee hash, or a different fee hash.",
        ] {
            assert!(text.contains(phrase), "{phrase}");
        }
        assert!(!text.contains("did not confirm the requested order"));
        assert!(!text.contains("did not confirm the requested bid order"));
    }
    for (args, rule) in [
        (&["post", "--help"][..], "no fee is sent unless the prepared draft repeats the requested order"),
        (&["task", "edit", "--help"][..], "a PUT confirms the order before the content PATCH. A content edit withdraws pending bids"),
    ] {
        let output = run_cli(&server, args).await;
        assert!(output.status.success());
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(help.split_whitespace().collect::<Vec<_>>().join(" ").contains(rule), "missing {rule}: {help}");
        for term in ["--bid-order", "price_only", "light", "medium", "strong"] {
            assert!(
                help.contains(term) && guide.contains(term),
                "missing {term}: {help}"
            );
        }
    }
    let output = run_cli(&server, &["task", "bids", "--help"]).await;
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("task order") && guide.contains("task order"));
    assert!(help.contains("View sort only") && guide.contains("for this view only"));
    assert!(help.contains("--sort price") && guide.contains("--sort price"));
    assert!(!help.contains("Omit for lowest price first") && !guide.contains("lowest price first"));
    assert!(server.received_requests().await.unwrap().is_empty());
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
    let cases = [
        ("page-1", json!([]), bid_meta()),
        (
            "page-2",
            json!([ordered_bid(
                BID_ID,
                "1.000001",
                "1.1000010999999999999999999999994999995",
                Some("80.0000000000000000000000000001"),
                None
            )]),
            order_meta("medium", "task", false, 1),
        ),
    ];
    for (cursor, bids, meta) in cases {
        mock_bid_page(
            bids_request()
                .and(query_param("limit", "100"))
                .and(query_param("cursor", cursor))
                .and(|r: &Request| r.url.query_pairs().count() == 2 && r.body.is_empty()),
            &server,
            &bids,
            &meta,
        )
        .await;
        let command = Command::Bids(BidsArgs {
            id: TASK_ID.into(),
            cursor: Some(cursor.into()),
            limit: 100,
        });
        let result = run(&ctx_for(&server, Some("test-key")), command)
            .await
            .unwrap();
        assert_eq!(
            envelope_value(&result)["data"],
            json!({"task_id": TASK_ID, "bids": bids, "meta": meta})
        );
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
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

fn refused_submit_body(results: Vec<Value>) -> Value {
    json!({
        "success": false, "task_id": TASK_ID, "status": "in_progress",
        "message": "Completion criteria not met",
        "evaluation": {
            "passed": false, "criteria_results": results,
            "evaluated_at": "2026-12-28T00:00:00Z", "summary": "private summary"
        }
    })
}

fn submit_check(
    description: &str,
    check_type: &str,
    expected_value: &str,
    passed: bool,
    evidence: &str,
    error: Option<&str>,
) -> Value {
    json!({
        "criterion": {
            "description": description, "check_type": check_type, "expected_value": expected_value,
            "check_expression": "private expression", "target_artifact_pattern": "private pattern"
        },
        "passed": passed, "evidence": evidence, "error": error
    })
}

async fn run_refused_submit(response: ResponseTemplate) -> std::process::Output {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/submit")))
        .and(|request: &Request| request.url.query().is_none())
        .and(header("x-api-key", "test-key"))
        .and(header("api-version", "1.0.0"))
        .and(header("content-type", "application/json"))
        .and(body_json(json!({"summary": "work"})))
        .respond_with(response.insert_header("x-request-id", "case492"))
        .expect(1)
        .mount(&server)
        .await;
    let output = run_cli(&server, &["task", "submit", TASK_ID, "--summary", "work"]).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    server.verify().await;
    output
}

fn submit_validation(output: &std::process::Output) -> Value {
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["environment"], "local");
    assert_eq!(envelope["dry_run"], false);
    assert_eq!(envelope["correlation_id"], "case492");
    assert_eq!(
        envelope["security_warnings"],
        json!([{
            "code": "custom_endpoints_allowed",
            "message": "--allow-custom-endpoints is in effect: custom API endpoints are permitted."
        }])
    );
    envelope
}

#[tokio::test]
async fn submit_refusal_shows_failed_checks_in_server_order() {
    let body = refused_submit_body(vec![
        submit_check(
            "Rows",
            "count",
            "50",
            false,
            "Count: 3, Expected: 50",
            Some("too few"),
        ),
        submit_check("Title", "regex", "true", true, "Title matched", None),
        submit_check(
            "Report",
            "file_exists",
            "true",
            false,
            "No report",
            Some("not found"),
        ),
    ]);
    let output = run_refused_submit(ResponseTemplate::new(422).set_body_json(body)).await;
    let envelope = submit_validation(&output);
    assert_eq!(
        envelope["error"],
        json!({
            "code": "validation",
            "message": "validation [validation_error]: Completion criteria not met",
            "completion": {
                "failed_count": 2, "total_count": 3, "omitted_count": 0,
                "failed_checks": [
                    {
                        "description": "Rows", "check_type": "count", "expected_value": "50",
                        "evidence": "Count: 3, Expected: 50", "error": "too few", "truncated_fields": []
                    },
                    {
                        "description": "Report", "check_type": "file_exists", "expected_value": "true",
                        "evidence": "No report", "error": "not found", "truncated_fields": []
                    }
                ]
            }
        })
    );
}

#[tokio::test]
async fn submit_refusal_keeps_evidence_without_error() {
    let first = submit_check("Report", "file_exists", "true", false, "A", Some("failed"));
    let mut second = first.clone();
    second["evidence"] = json!("B");
    let results = vec![first, second];
    let expected = |evidence, error| {
        json!({
            "description": "Report", "check_type": "file_exists", "expected_value": "true",
            "evidence": evidence, "error": error, "truncated_fields": []
        })
    };
    for (replacement, expected_error) in [
        (Some(json!("failed")), Some("failed")),
        (Some(Value::Null), None),
        (None, None),
    ] {
        let mut results = results.clone();
        if let Some(value) = replacement {
            results[0]["error"] = value;
        } else {
            results[0].as_object_mut().unwrap().remove("error").unwrap();
        }
        let output = run_refused_submit(
            ResponseTemplate::new(422).set_body_json(refused_submit_body(results)),
        )
        .await;
        assert_eq!(
            submit_validation(&output)["error"]["completion"],
            json!({
                "failed_count": 2, "total_count": 2, "omitted_count": 0,
                "failed_checks": [expected("A", expected_error), expected("B", Some("failed"))]
            })
        );
    }

    let mut passed = results;
    for row in &mut passed {
        row["passed"] = json!(true);
    }
    let output =
        run_refused_submit(ResponseTemplate::new(422).set_body_json(refused_submit_body(passed)))
            .await;
    assert_eq!(
        submit_validation(&output)["error"]["completion"],
        json!({"failed_count": 0, "total_count": 2, "omitted_count": 0, "failed_checks": []})
    );
}

#[tokio::test]
async fn submit_refusal_bounds_and_sanitizes_check_text() {
    let controls = [
        '\x1b', '\0', '\r', '\n', '\x7f', '\u{009b}', '\u{061c}', '\u{200e}', '\u{200f}',
        '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}',
        '\u{2068}', '\u{2069}', '\u{2028}', '\u{2029}',
    ];
    let input_controls: String = controls.iter().collect();
    let prefix = "é".repeat(256 - controls.len());
    let sanitized = format!("{}{prefix}", "�".repeat(controls.len()));
    let base = submit_check("Rows", "count", "50", false, "Count: 3", Some("too few"));
    for (field, pointer) in [
        ("description", "/criterion/description"),
        ("expected_value", "/criterion/expected_value"),
        ("evidence", "/evidence"),
        ("error", "/error"),
    ] {
        for (suffix, truncated_fields) in [("", json!([])), ("末", json!([field]))] {
            let mut check = base.clone();
            *check.pointer_mut(pointer).unwrap() =
                json!(format!("{input_controls}{prefix}{suffix}"));
            let output = run_refused_submit(
                ResponseTemplate::new(422).set_body_json(refused_submit_body(vec![check])),
            )
            .await;
            let completion = &submit_validation(&output)["error"]["completion"];
            let line = std::str::from_utf8(&output.stdout)
                .unwrap()
                .strip_suffix('\n')
                .unwrap();
            let decoded = completion["failed_checks"][0][field].as_str().unwrap();
            for ch in controls {
                assert!(
                    !line.contains(ch),
                    "raw stdout contains {ch:?} from {field}"
                );
                assert!(!decoded.contains(ch), "decoded {field} contains {ch:?}");
            }
            let mut expected = json!({
                "description": "Rows", "check_type": "count", "expected_value": "50",
                "evidence": "Count: 3", "error": "too few", "truncated_fields": truncated_fields
            });
            expected[field] = json!(sanitized);
            assert_eq!(
                *completion,
                json!({"failed_count": 1, "total_count": 1, "omitted_count": 0, "failed_checks": [expected]}),
                "{field}, suffix {suffix:?}"
            );
        }
    }

    for (failed, omitted) in [(10, 0), (12, 2)] {
        let mut results: Vec<_> = (0..failed)
            .map(|i| submit_check(&format!("Rows {i}"), "count", "50", false, "Count: 3", None))
            .collect();
        results.insert(
            1,
            submit_check("Pass", "regex", "true", true, "matched", None),
        );
        let output = run_refused_submit(
            ResponseTemplate::new(422).set_body_json(refused_submit_body(results)),
        )
        .await;
        let completion = &submit_validation(&output)["error"]["completion"];
        assert_eq!(completion["failed_count"], failed);
        assert_eq!(completion["total_count"], failed + 1);
        assert_eq!(completion["omitted_count"], omitted);
        let names: Vec<_> = completion["failed_checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["description"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "Rows 0", "Rows 1", "Rows 2", "Rows 3", "Rows 4", "Rows 5", "Rows 6", "Rows 7",
                "Rows 8", "Rows 9"
            ]
        );
    }
}

#[tokio::test]
async fn submit_keeps_original_error_for_other_or_unreadable_422() {
    let valid = refused_submit_body(vec![submit_check(
        "Report",
        "file_exists",
        "true",
        false,
        "No report",
        None,
    )]);
    let mut missing_results = valid.clone();
    missing_results["evaluation"]
        .as_object_mut()
        .unwrap()
        .remove("criteria_results")
        .unwrap();
    let missing_summary = json!({"error": "missing_summary", "message": "missing summary"});
    let mut over_cap = valid.to_string();
    over_cap.push_str(&" ".repeat(65_537 - over_cap.len()));
    for (label, body, message) in [
        (
            "unrelated error",
            missing_summary.to_string(),
            "validation [missing_summary]: missing summary",
        ),
        (
            "non-JSON",
            "not json".into(),
            "validation [validation_error]: not json",
        ),
        (
            "cut JSON",
            "{\"message\":".into(),
            "validation [validation_error]: {\"message\":",
        ),
        (
            "empty",
            String::new(),
            "validation [validation_error]: request body failed validation",
        ),
        (
            "over cap",
            over_cap,
            "validation [validation_error]: request body failed validation",
        ),
        (
            "missing results",
            missing_results.to_string(),
            "validation [validation_error]: Completion criteria not met",
        ),
    ] {
        let output =
            run_refused_submit(ResponseTemplate::new(422).set_body_raw(body, "application/json"))
                .await;
        assert_eq!(
            submit_validation(&output)["error"],
            json!({"code": "validation", "message": message}),
            "{label}"
        );
    }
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
