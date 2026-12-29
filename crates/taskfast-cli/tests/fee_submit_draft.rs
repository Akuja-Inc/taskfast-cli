// SPDX-License-Identifier: MIT
//! `taskfast fee submit-draft`: finish a draft whose fee is already paid, with
//! the real binary, an empty environment and no wallet.

mod common;

use std::path::Path;
use std::process::Output;

use serde_json::{json, Value};
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DRAFT_ID: &str = "11111111-2222-3333-4444-555555555555";
const TASK_ID: &str = "99999999-2222-3333-4444-555555555555";

fn tx_hash() -> String {
    format!("0x{}", "ab".repeat(32))
}

async fn submit_draft(api: &MockServer, extra: &[&str], hash: &str) -> Output {
    let home = common::private_tempdir();
    run_cli(
        api,
        home.path(),
        extra,
        &["fee", "submit-draft", DRAFT_ID, "--tx-hash", hash],
    )
    .await
}

async fn run_cli(api: &MockServer, home: &Path, extra: &[&str], args: &[&str]) -> Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
    command
        .current_dir(home)
        .env_clear()
        .env("TEMPO_RPC_URL", api.uri())
        .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
        .args(["--api-base", &api.uri(), "--api-key", "k"])
        .args(extra)
        .args(args);
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
}

async fn mount_submit(api: &MockServer, reply: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(format!("/task_drafts/{DRAFT_ID}/submit")))
        .and(header("x-api-key", "k"))
        .and(header("content-type", "application/json"))
        .and(header("accept", "application/json"))
        .and(header("api-version", "1.0.0"))
        .and(|r: &wiremock::Request| r.url.query().is_none())
        .and(body_json(json!({ "signature": tx_hash() })))
        .respond_with(reply)
        .expect(1)
        .mount(api)
        .await;
}

/// One request as the server saw it: line, query, API key and body.
type Seen = (String, Option<String>, Option<String>, Value);

async fn requests(api: &MockServer) -> Vec<Seen> {
    let received = api.received_requests().await.unwrap();
    received
        .iter()
        .map(|r| {
            (
                format!("{} {}", r.method, r.url.path()),
                r.url.query().map(String::from),
                r.headers
                    .get("x-api-key")
                    .map(|v| v.to_str().unwrap().to_string()),
                serde_json::from_slice(&r.body).unwrap_or(Value::Null),
            )
        })
        .collect()
}

fn one_submit() -> [Seen; 1] {
    [(
        format!("POST /task_drafts/{DRAFT_ID}/submit"),
        None,
        Some("k".to_string()),
        json!({ "signature": tx_hash() }),
    )]
}

fn envelope(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).expect("a JSON envelope")
}

#[tokio::test]
async fn fee_submit_draft_makes_the_task_with_one_request_and_no_wallet() {
    let api = MockServer::start().await;
    mount_submit(
        &api,
        ResponseTemplate::new(201).set_body_json(json!({
            "id": TASK_ID,
            "status": "open",
            "bid_order": "medium",
            "submission_fee_status": null,
            "submission_fee_tx_hash": tx_hash(),
        })),
    )
    .await;

    let out = submit_draft(&api, &[], &tx_hash()).await;

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(requests(&api).await, one_submit());
    assert_eq!(
        envelope(&out)["data"],
        json!({
            "task_id": TASK_ID,
            "draft_id": DRAFT_ID,
            "submission_fee_tx_hash": tx_hash(),
            "status": "open",
            "submission_fee_status": null,
            "message": null,
        })
    );
}

#[tokio::test]
async fn a_blocked_hash_only_submit_defers_payment_advice_to_task_detail() {
    const BLOCKED: &str = "blocked_on_submission_fee_debt";
    let hash = tx_hash();
    let lookup = format!("taskfast task get {TASK_ID}");
    for (server_hash, fee_status) in [
        (Some(hash.as_str()), Some("pending_confirmation")),
        (Some(hash.as_str()), None),
        (None, None),
        (None, Some("pending_confirmation")),
    ] {
        for next_action in [None, Some("retry_submission_fee")] {
            let api = MockServer::start().await;
            let home = common::private_tempdir();
            mount_submit(
                &api,
                ResponseTemplate::new(201).set_body_json(json!({
                    "id": TASK_ID,
                    "status": BLOCKED,
                    "bid_order": "medium",
                    "submission_fee_status": fee_status,
                    "submission_fee_tx_hash": server_hash,
                })),
            )
            .await;
            Mock::given(method("GET"))
                .and(path(format!("/tasks/{TASK_ID}")))
                .and(header("x-api-key", "k"))
                .and(header("accept", "application/json"))
                .and(header("api-version", "1.0.0"))
                .and(|r: &wiremock::Request| {
                    r.url.query().is_none()
                        && r.body.is_empty()
                        && !r.headers.contains_key("content-type")
                })
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": TASK_ID,
                    "status": BLOCKED,
                    "bid_order": "medium",
                    "submission_fee_tx_hash": hash,
                    "submission_fee_status": "failed",
                    "actionable": false,
                    "blocked_reason": "submission_fee_debt",
                    "next_action": next_action,
                })))
                .expect(1)
                .mount(&api)
                .await;

            let submitted = run_cli(
                &api,
                home.path(),
                &[],
                &["fee", "submit-draft", DRAFT_ID, "--tx-hash", &hash],
            )
            .await;
            assert_eq!(submitted.status.code(), Some(0), "{submitted:?}");
            assert_eq!(requests(&api).await, one_submit());
            let submit = envelope(&submitted);
            assert_eq!(submit["ok"], true);
            let data = &submit["data"];
            let message = data["message"].as_str().unwrap();
            assert_eq!(
                *data,
                json!({
                    "task_id": TASK_ID,
                    "draft_id": DRAFT_ID,
                    "submission_fee_tx_hash": hash,
                    "status": BLOCKED,
                    "submission_fee_status": fee_status,
                    "message": message,
                })
            );
            let got = run_cli(&api, home.path(), &[], &["task", "get", TASK_ID]).await;
            assert_eq!(got.status.code(), Some(0), "{got:?}");
            let detail = envelope(&got);
            assert_eq!(detail["ok"], true);
            let task = &detail["data"]["task"];
            assert_eq!(task["id"], TASK_ID);
            assert_eq!(task["status"], BLOCKED);
            assert_eq!(task["submission_fee_status"], "failed");
            assert_eq!(task["next_action"], json!(next_action));
            let [post] = one_submit();
            assert_eq!(
                requests(&api).await,
                [
                    post,
                    (
                        format!("GET /tasks/{TASK_ID}"),
                        None,
                        Some("k".into()),
                        Value::Null
                    ),
                ]
            );

            let stderr = String::from_utf8_lossy(&submitted.stderr);
            for text in [message, stderr.as_ref()] {
                let lower = text.to_ascii_lowercase();
                assert!(
                    ![
                        "confirming",
                        "pending on-chain confirmation",
                        "once confirmed"
                    ]
                    .into_iter()
                    .any(|phrase| lower.contains(phrase)),
                    "{text}"
                );
                assert!(text.contains(&lookup), "{text}");
                assert!(!text.contains("taskfast task retry-fee"), "{text}");
            }
            assert!(message.contains("data.task.next_action"), "{message}");
            assert!(message.contains("retry_submission_fee"), "{message}");
            if server_hash.is_none() {
                assert!(
                    message.contains("TaskFast did not return a fee hash."),
                    "{message}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_hash_only_submit_reports_the_different_server_fee_hash_without_paying_again() {
    let api = MockServer::start().await;
    let server_hash = format!("0x{}", "cd".repeat(32));
    mount_submit(
        &api,
        ResponseTemplate::new(201).set_body_json(json!({
            "id": TASK_ID,
            "status": "open",
            "bid_order": "medium",
            "submission_fee_status": null,
            "submission_fee_tx_hash": server_hash,
        })),
    )
    .await;

    let out = submit_draft(&api, &[], &tx_hash()).await;

    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(requests(&api).await, one_submit());
    let submit = envelope(&out);
    assert_eq!(submit["ok"], true);
    assert_eq!(submit["data"]["submission_fee_tx_hash"], server_hash);
    let message = submit["data"]["message"].as_str().unwrap();
    for sentence in [
        "TaskFast already has this draft with another fee transfer.",
        "This run paid nothing more.",
        "Do not pay again.",
    ] {
        assert!(message.contains(sentence), "{message}");
    }
    assert_eq!(
        submit["data"],
        json!({
            "task_id": TASK_ID,
            "draft_id": DRAFT_ID,
            "submission_fee_tx_hash": server_hash,
            "status": "open",
            "submission_fee_status": null,
            "message": message,
        })
    );
}

#[tokio::test]
async fn a_hash_only_submit_ignores_a_server_hash_of_the_wrong_length() {
    for len in [31, 33] {
        let api = MockServer::start().await;
        let invalid = format!("0x{}", "fe".repeat(len));
        mount_submit(
            &api,
            ResponseTemplate::new(201).set_body_json(json!({
                "id": TASK_ID,
                "status": "blocked_on_submission_fee_debt",
                "bid_order": "medium",
                "submission_fee_status": "pending_confirmation",
                "submission_fee_tx_hash": invalid,
            })),
        )
        .await;
        let out = submit_draft(&api, &[], &tx_hash()).await;
        assert!(out.status.success());
        assert_eq!(requests(&api).await, one_submit());
        for stream in [&out.stdout, &out.stderr] {
            assert!(
                !String::from_utf8_lossy(stream).contains(&invalid),
                "printed an invalid fee hash"
            );
        }
        let data = &envelope(&out)["data"];
        assert_eq!(data["submission_fee_tx_hash"], tx_hash());
        assert_eq!(data["submission_fee_status"], "pending_confirmation");
        assert!(data["message"]
            .as_str()
            .unwrap()
            .contains("did not return a fee hash"));
    }
}

#[tokio::test]
async fn fee_submit_draft_refuses_anything_but_a_32_byte_hash_before_any_request() {
    let api = MockServer::start().await;
    let raw_transaction = format!("0x02f8{}", "ab".repeat(110));
    let short = format!("0x{}", "ab".repeat(31));
    let long = format!("0x{}", "ab".repeat(33));
    let not_hex = format!("0x{}", "zz".repeat(32));
    for hash in [&raw_transaction, &short, &long, &not_hex, ""] {
        let out = submit_draft(&api, &[], hash).await;
        assert_eq!(out.status.code(), Some(2), "{hash}");
    }
    assert_eq!(requests(&api).await, []);
}

#[tokio::test]
async fn fee_submit_draft_reports_a_server_refusal_and_keeps_the_ids() {
    for (status, code) in [
        (404, "draft_not_found"),
        (402, "submission_fee_charge_failed"),
    ] {
        let api = MockServer::start().await;
        mount_submit(
            &api,
            ResponseTemplate::new(status)
                .set_body_json(json!({"error": code, "message": "refused"})),
        )
        .await;

        let out = submit_draft(&api, &[], &tx_hash()).await;

        assert_eq!(out.status.code(), Some(7), "{code}");
        let error = envelope(&out)["error"].clone();
        assert_eq!(error["code"], "validation", "{error}");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.starts_with(&format!("validation [{code}]:")),
            "{message}"
        );
        assert_eq!(error["partial"]["draft_id"], DRAFT_ID, "{error}");
        assert_eq!(error["partial"]["signed_tx_hash"], tx_hash(), "{error}");
        assert_eq!(requests(&api).await, one_submit(), "{code}");
    }
}

#[tokio::test]
async fn fee_submit_draft_dry_run_sends_nothing() {
    let api = MockServer::start().await;

    let home = common::private_tempdir();
    let state = home.path().join(".taskfast");
    taskfast_cli::config::Config::default()
        .save(&state.join("config.json"))
        .unwrap();
    let journal = state.join("fee_retries.json");
    let hash = format!("{:#x}", alloy_primitives::keccak256([1u8]));
    let original = json!({
        format!("draft:{DRAFT_ID}"): "0x01",
        format!("draft-lock:{DRAFT_ID}"): home.path().join("wallet.json"),
    })
    .to_string();
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    options
        .write(true)
        .create_new(true)
        .open(&journal)
        .unwrap()
        .write_all(original.as_bytes())
        .unwrap();

    for flags in [
        ["--dry-run"].as_slice(),
        ["--dry-run", "--saved-transfer"].as_slice(),
    ] {
        let out = run_cli(
            &api,
            home.path(),
            flags,
            &["fee", "submit-draft", DRAFT_ID, "--tx-hash", &hash],
        )
        .await;

        assert_eq!(out.status.code(), Some(0), "{flags:?}: {out:?}");
        let dry_run = envelope(&out);
        assert_eq!(dry_run["ok"], true);
        assert_eq!(dry_run["dry_run"], true);
        assert_eq!(
            dry_run["data"],
            json!({
                "action": "would_submit_draft",
                "draft_id": DRAFT_ID,
                "submission_fee_tx_hash": hash,
            }),
            "{flags:?}"
        );
        assert_eq!(requests(&api).await, [], "{flags:?}");
        assert_eq!(
            std::fs::read(&journal).unwrap(),
            original.as_bytes(),
            "{flags:?}"
        );
    }
}
