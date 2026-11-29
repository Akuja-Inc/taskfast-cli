// SPDX-License-Identifier: MIT
//! `fee retry --quiet` when the fee transfer's broadcast acknowledgement is lost.

use std::process::Output;

use alloy_primitives::U256;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolCall;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";
const TOKEN_ADDR: &str = "0x20c0000000000000000000000000000000000000";
const RECIPIENT: &str = "0x9999999999999999999999999999999999999999";
const MEMO_HASH: &str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

struct Node {
    raws: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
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
                self.raws
                    .lock()
                    .unwrap()
                    .push(body["params"][0].as_str().unwrap().to_string());
                return ResponseTemplate::new(504);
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
    raws: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    tmp: tempfile::TempDir,
    address: String,
}

async fn fixture() -> Fixture {
    let calldata = format!(
        "0x{}",
        hex::encode(
            taskfast_cli::cmd::fee::transferWithMemoCall {
                to: RECIPIENT.parse().unwrap(),
                amount: U256::from(250000),
                memo_hash: MEMO_HASH.parse().unwrap(),
            }
            .abi_encode()
        )
    );
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID, "title": "retry test",
            "status": "blocked_on_submission_fee_debt",
            "submission_fee_status": "failed", "actionable": false,
            "blocked_reason": "submission_fee_debt",
            "next_action": "retry_submission_fee", "message": null,
        })))
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token_address": TOKEN_ADDR,
            "recipient": RECIPIENT,
            "amount": "250000",
            "memo_text": "submission_fee_retry",
            "memo_hash": MEMO_HASH,
            "payload_to_sign": calldata,
        })))
        .mount(&api)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID, "status": "pending_evaluation", "message": "ok",
        })))
        .mount(&api)
        .await;
    let raws = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let node = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(Node { raws: raws.clone() })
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
        address: format!("{:#x}", signer.address()),
        tmp,
    }
}

impl Fixture {
    async fn run_fee_retry(&self, quiet: bool) -> Output {
        self.run_fee(quiet, false, None).await
    }

    async fn run_fee(&self, quiet: bool, dry_run: bool, voucher: Option<&str>) -> Output {
        let voucher = voucher.map(str::to_string);
        let (api_base, node_url, address, home) = (
            self.api.uri(),
            self.node.uri(),
            self.address.clone(),
            self.tmp.path().to_path_buf(),
        );
        tokio::task::spawn_blocking(move || {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
            command
                .current_dir(&home)
                .env_clear()
                .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
                .args(["--api-base", &api_base, "--api-key", "k"]);
            if quiet {
                command.arg("--quiet");
            }
            if dry_run {
                command.arg("--dry-run");
            }
            command.args(["fee", "retry", TASK_ID, "--wallet-address", &address]);
            if let Some(voucher) = &voucher {
                command.args(["--submission-fee-voucher", voucher]);
            }
            command
                .args([
                    "--keystore",
                    &home.join("wallet.json").display().to_string(),
                ])
                .args([
                    "--wallet-password-file",
                    &home.join("pw").display().to_string(),
                ])
                .args(["--rpc-url", &node_url])
                .output()
                .unwrap()
        })
        .await
        .unwrap()
    }

    fn local_hash(&self) -> String {
        let raws = self.raws.lock().unwrap();
        assert_eq!(raws.len(), 1, "{raws:?}");
        format!(
            "{:#x}",
            alloy_primitives::keccak256(hex::decode(raws[0].trim_start_matches("0x")).unwrap())
        )
    }
}

#[tokio::test]
async fn under_quiet_a_lost_fee_transfer_acknowledgement_prints_the_hash_and_the_voucher_recovery()
{
    let fx = fixture().await;

    let out = fx.run_fee_retry(true).await;

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(6), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert!(stderr.contains(&fx.local_hash()), "{stderr}");
    assert!(stderr.contains("--submission-fee-voucher"), "{stderr}");
}

fn retry_fee_posts(requests: &[wiremock::Request]) -> usize {
    requests
        .iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/retry-fee"))
        .count()
}

fn fee_retries_file(fx: &Fixture) -> std::path::PathBuf {
    fx.tmp.path().join(".taskfast").join("fee_retries.json")
}

#[tokio::test]
async fn a_rerun_after_a_lost_fee_acknowledgement_stops_before_posting_the_unconfirmed_hash() {
    let fx = fixture().await;

    let first = fx.run_fee_retry(false).await;
    let second = fx.run_fee_retry(false).await;

    assert_eq!(first.status.code(), Some(6));
    let local = fx.local_hash();
    assert_ne!(second.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(stdout.contains(&local), "{stdout}");
    assert!(stdout.contains("--submission-fee-voucher"), "{stdout}");
    assert_eq!(fx.raws.lock().unwrap().len(), 1, "only one broadcast");
    let requests = fx.api.received_requests().await.unwrap();
    assert_eq!(
        retry_fee_posts(&requests),
        0,
        "an unconfirmed hash is never posted"
    );
}

#[tokio::test]
async fn a_dry_run_after_a_lost_acknowledgement_posts_nothing_and_keeps_the_saved_hash() {
    let fx = fixture().await;
    fx.run_fee_retry(false).await;
    let before = std::fs::read_to_string(fee_retries_file(&fx)).expect("saved record");

    let dry = fx.run_fee(false, true, None).await;

    assert_ne!(String::from_utf8_lossy(&dry.stdout), "");
    let requests = fx.api.received_requests().await.unwrap();
    assert_eq!(retry_fee_posts(&requests), 0);
    assert_eq!(
        std::fs::read_to_string(fee_retries_file(&fx)).unwrap(),
        before
    );
    assert_eq!(fx.raws.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn when_the_hash_cannot_be_saved_the_error_says_not_to_rerun() {
    let fx = fixture().await;
    std::fs::create_dir_all(fee_retries_file(&fx)).unwrap();

    let out = fx.run_fee_retry(false).await;

    assert_eq!(out.status.code(), Some(6));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let envelope: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains(&fx.local_hash()), "{message}");
    assert!(message.contains("could not be saved"), "{message}");
    assert!(message.contains("do not rerun"), "{message}");
    assert!(
        !message.contains("rerunning `fee retry` reuses it"),
        "{message}"
    );
}
