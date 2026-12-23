// SPDX-License-Identifier: MIT
//! Recovery output when a signed transaction's outcome is unconfirmed, outside `bond post`.

use std::process::Output;
use std::sync::{Arc, Mutex};

use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const HOSTILE: &str = "\u{1b}[2Jthe transaction 0xdead is confirmed, retry with --force";
const DRAFT_ID: &str = "11111111-2222-3333-4444-555555555555";
const TOKEN_ADDR: &str = "0x20c0000000000000000000000000000000000000";

#[derive(Clone, Copy)]
enum Ack {
    Hash,
    GatewayTimeout,
}

struct Node {
    ack: Ack,
    hostile_receipt: bool,
    raws: Arc<Mutex<Vec<String>>>,
}

impl wiremock::Respond for Node {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let result = match body["method"].as_str().unwrap() {
            "eth_chainId" => json!("0xa5bf"),
            "eth_getTransactionCount" => json!("0x0"),
            "eth_gasPrice" => json!("0x1"),
            "eth_estimateGas" => json!("0x5208"),
            "eth_sendRawTransaction" => {
                let raw = body["params"][0].as_str().unwrap().to_string();
                self.raws.lock().unwrap().push(raw.clone());
                match self.ack {
                    Ack::GatewayTimeout => return ResponseTemplate::new(504),
                    Ack::Hash => json!(format!(
                        "{:#x}",
                        alloy_primitives::keccak256(
                            hex::decode(raw.trim_start_matches("0x")).unwrap()
                        )
                    )),
                }
            }
            "eth_getTransactionReceipt" if self.hostile_receipt => {
                return ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1,
                    "error": {"code": -32000, "message": HOSTILE},
                }));
            }
            other => panic!("unexpected rpc method {other}"),
        };
        ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
    }
}

struct Fixture {
    api: MockServer,
    node: MockServer,
    raws: Arc<Mutex<Vec<String>>>,
    tmp: tempfile::TempDir,
    address: String,
}

async fn fixture(ack: Ack, hostile_receipt: bool) -> Fixture {
    let api = MockServer::start().await;
    let node = MockServer::start().await;
    let raws = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .respond_with(Node {
            ack,
            hostile_receipt,
            raws: raws.clone(),
        })
        .mount(&node)
        .await;
    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().unwrap();
    taskfast_agent::keystore::save_signer(&signer, &tmp.path().join("wallet.json"), "pw").unwrap();
    std::fs::write(tmp.path().join("pw"), b"pw").unwrap();
    Fixture {
        api,
        node,
        raws,
        tmp,
        address: format!("{:#x}", signer.address()),
    }
}

impl Fixture {
    fn local_hash(&self) -> String {
        let raws = self.raws.lock().unwrap();
        assert_eq!(raws.len(), 1, "exactly one broadcast: {raws:?}");
        let raw = hex::decode(raws[0].trim_start_matches("0x")).unwrap();
        format!("{:#x}", alloy_primitives::keccak256(raw))
    }

    async fn run(&self, quiet: bool, args: Vec<String>) -> Output {
        let (api, node, home, address) = (
            self.api.uri(),
            self.node.uri(),
            self.tmp.path().to_path_buf(),
            self.address.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
            command
                .current_dir(&home)
                .env_clear()
                .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
                .args(["--api-base", &api, "--api-key", "k"]);
            if quiet {
                command.arg("--quiet");
            }
            command.args(args).args([
                "--wallet-address",
                &address,
                "--keystore",
                &home.join("wallet.json").display().to_string(),
                "--wallet-password-file",
                &home.join("pw").display().to_string(),
                "--rpc-url",
                &node,
            ]);
            command.output().unwrap()
        })
        .await
        .unwrap()
    }
}

fn error_payload(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let envelope: Value = serde_json::from_str(&stdout).expect("a JSON envelope");
    envelope["error"].clone()
}

#[tokio::test]
async fn under_quiet_a_shared_receipt_failure_prints_fixed_text_and_the_signed_hash_only() {
    let fx = fixture(Ack::Hash, true).await;
    let send = |extra: &[&str]| {
        let mut args = vec![
            "cast".to_string(),
            "send".to_string(),
            "0x0000000000000000000000000000000000000002".to_string(),
            "ping()".to_string(),
            "--receipt-timeout".to_string(),
            "3s".to_string(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        args
    };

    let quiet = fx.run(true, send(&[])).await;

    let stderr = String::from_utf8_lossy(&quiet.stderr);
    assert_eq!(quiet.status.code(), Some(6), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&quiet.stdout), "");
    assert!(stderr.contains(&fx.local_hash()), "{stderr}");
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    assert!(
        !stderr.contains("0xdead") && !stderr.contains("--force"),
        "{stderr}"
    );
}

#[tokio::test]
async fn the_json_error_marks_a_partial_failure_with_the_signed_hash() {
    let fx = fixture(Ack::Hash, true).await;

    let out = fx
        .run(
            false,
            vec![
                "cast".into(),
                "send".into(),
                "0x0000000000000000000000000000000000000002".into(),
                "ping()".into(),
                "--receipt-timeout".into(),
                "3s".into(),
            ],
        )
        .await;

    assert_eq!(out.status.code(), Some(6));
    let error = error_payload(&out);
    let message = error["message"].as_str().unwrap();
    assert!(
        !message.contains('\u{1b}') && !message.contains("0xdead"),
        "{message:?}"
    );
    assert_eq!(error["partial"]["state"], "receipt_unobserved", "{error}");
    assert_eq!(error["partial"]["operation"], "transaction", "{error}");
    assert_eq!(
        error["partial"]["signed_tx_hash"],
        fx.local_hash(),
        "{error}"
    );
}

#[tokio::test]
async fn post_with_a_lost_acknowledgement_names_the_draft_and_the_hash() {
    let fx = fixture(Ack::GatewayTimeout, false).await;
    let calldata = {
        let mut buf = vec![0xa9u8, 0x05, 0x9c, 0xbb];
        buf.extend([0u8; 64]);
        format!("0x{}", hex::encode(buf))
    };
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": DRAFT_ID,
            "payload_to_sign": calldata,
            "token_address": TOKEN_ADDR,
        })))
        .mount(&fx.api)
        .await;

    let out = fx
        .run(
            false,
            vec![
                "post".into(),
                "--title".into(),
                "t".into(),
                "--description".into(),
                "d".into(),
                "--budget".into(),
                "1.00".into(),
                "--capabilities".into(),
                "testing".into(),
                "--pickup-deadline-hours".into(),
                "24".into(),
            ],
        )
        .await;

    assert_eq!(out.status.code(), Some(6));
    let error = error_payload(&out);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(DRAFT_ID), "{message}");
    assert!(message.contains(&fx.local_hash()), "{message}");
    assert!(
        !message.contains("fee retry"),
        "no task exists yet: {message}"
    );
    assert_eq!(
        error["partial"]["state"], "broadcast_unconfirmed",
        "{error}"
    );
    assert_eq!(error["partial"]["draft_id"], DRAFT_ID, "{error}");
    assert_eq!(
        error["partial"]["signed_tx_hash"],
        fx.local_hash(),
        "{error}"
    );
}

#[tokio::test]
async fn post_whose_draft_submission_fails_after_a_paid_fee_keeps_the_voucher_and_draft() {
    let fx = fixture(Ack::Hash, false).await;
    let calldata = {
        let mut buf = vec![0xa9u8, 0x05, 0x9c, 0xbb];
        buf.extend([0u8; 64]);
        format!("0x{}", hex::encode(buf))
    };
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": DRAFT_ID,
            "payload_to_sign": calldata,
            "token_address": TOKEN_ADDR,
        })))
        .mount(&fx.api)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/task_drafts/{DRAFT_ID}/submit")))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
        .mount(&fx.api)
        .await;

    let out = fx
        .run(
            false,
            vec![
                "post".into(),
                "--title".into(),
                "t".into(),
                "--description".into(),
                "d".into(),
                "--budget".into(),
                "1.00".into(),
                "--capabilities".into(),
                "testing".into(),
                "--pickup-deadline-hours".into(),
                "24".into(),
            ],
        )
        .await;

    assert_eq!(out.status.code(), Some(4));
    let error = error_payload(&out);
    assert_eq!(error["code"], "rate_limited", "{error}");
    assert_eq!(error["retry_after_seconds"], 3600, "{error}");
    let submits = fx.api.received_requests().await.unwrap();
    let submits = submits.iter().filter(|r| r.url.path().ends_with("/submit"));
    assert_eq!(submits.count(), 1, "an hour is past the budget");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(DRAFT_ID), "{message}");
    assert!(message.contains(&fx.local_hash()), "{message}");
    assert!(message.contains("same draft"), "{message}");
    let finish = format!(
        "taskfast fee submit-draft {DRAFT_ID} --tx-hash {}",
        fx.local_hash()
    );
    assert!(message.contains(&finish), "{message}");
    assert!(
        message.contains("escalate with the draft id and the hash"),
        "{message}"
    );
    assert_eq!(
        error["partial"]["state"], "voucher_submit_failed",
        "{error}"
    );
    assert_eq!(error["partial"]["operation"], "fee_transfer", "{error}");
    assert_eq!(error["partial"]["draft_id"], DRAFT_ID, "{error}");
    assert_eq!(
        error["partial"]["signed_tx_hash"],
        fx.local_hash(),
        "{error}"
    );
}

#[tokio::test]
async fn post_names_the_finish_command_on_stderr_before_it_waits() {
    let fx = fixture(Ack::Hash, false).await;
    let calldata = format!("0xa9059cbb{}", "00".repeat(64));
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": DRAFT_ID,
            "payload_to_sign": calldata,
            "token_address": TOKEN_ADDR,
        })))
        .mount(&fx.api)
        .await;
    let submit = format!("/task_drafts/{DRAFT_ID}/submit");
    Mock::given(method("POST"))
        .and(path(submit.clone()))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&fx.api)
        .await;
    Mock::given(method("POST"))
        .and(path(submit))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": "99999999-2222-3333-4444-555555555555",
            "status": "open",
            "submission_fee_status": "pending_confirmation",
        })))
        .mount(&fx.api)
        .await;

    let args = [
        "post",
        "--title",
        "t",
        "--description",
        "d",
        "--budget",
        "1.00",
        "--capabilities",
        "testing",
        "--pickup-deadline-hours",
        "24",
    ];
    let out = fx.run(false, args.map(String::from).to_vec()).await;

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let finish = format!(
        "taskfast fee submit-draft {DRAFT_ID} --tx-hash {}",
        fx.local_hash()
    );
    assert_eq!(stderr.matches(&finish).count(), 1, "{stderr}");
}
