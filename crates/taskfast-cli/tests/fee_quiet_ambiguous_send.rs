// SPDX-License-Identifier: MIT
//! `fee retry --quiet` when the fee transfer's broadcast acknowledgement is lost.

mod common;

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

#[tokio::test]
async fn under_quiet_a_lost_fee_transfer_acknowledgement_prints_the_hash_and_the_saved_hash_recovery(
) {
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
    let raws = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let node = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(Node { raws: raws.clone() })
        .mount(&node)
        .await;
    let signer = PrivateKeySigner::random();
    let tmp = common::private_tempdir();
    let keystore = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore, "pw").unwrap();
    let password = tmp.path().join("pw");
    std::fs::write(&password, b"pw").unwrap();
    let (api_base, node_url, address, home) = (
        api.uri(),
        node.uri(),
        format!("{:#x}", signer.address()),
        tmp.path().to_path_buf(),
    );

    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&home)
            .env_clear()
            .args([
                "--quiet",
                "--no-trace",
                "--env",
                "local",
                "--allow-custom-endpoints",
            ])
            .args(["--api-base", &api_base, "--api-key", "k"])
            .args(["fee", "retry", TASK_ID, "--wallet-address", &address])
            .args(["--keystore", &keystore.display().to_string()])
            .args(["--wallet-password-file", &password.display().to_string()])
            .args(["--rpc-url", &node_url])
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(6), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let raws = raws.lock().unwrap();
    assert_eq!(raws.len(), 1, "{raws:?}");
    let local = format!(
        "{:#x}",
        alloy_primitives::keccak256(hex::decode(raws[0].trim_start_matches("0x")).unwrap())
    );
    assert!(stderr.contains(&local), "{stderr}");
    assert!(stderr.contains("The hash is saved"), "{stderr}");
    assert!(stderr.contains("taskfast fee retry"), "{stderr}");
    assert!(!stderr.contains("--submission-fee-voucher"), "{stderr}");
}
