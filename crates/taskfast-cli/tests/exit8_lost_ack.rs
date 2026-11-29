// SPDX-License-Identifier: MIT
//! `task submit` after an accepted hand-in, when the chain node accepts the
//! signed `submitWork` but its acknowledgement is lost (a 504).

use std::sync::{Arc, Mutex};

use alloy_primitives::B256;
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";
const CONTRACT: &str = "0x0000000000000000000000000000000000000001";
const ESCROW_ID: &str = "0xabababababababababababababababababababababababababababababababab";

fn word(n: u64) -> String {
    format!("{n:064x}")
}

struct Node {
    worker: String,
    get_escrow_selector: String,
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
            "eth_call" => {
                let data = body["params"][0]["data"]
                    .as_str()
                    .or_else(|| body["params"][0]["input"].as_str())
                    .unwrap();
                let selector = &data[2..10];
                if selector == self.get_escrow_selector {
                    json!(format!(
                        "0x{}{:0>64}{}{}",
                        word(0),
                        self.worker.trim_start_matches("0x"),
                        "00".repeat(32 * 5),
                        word(1)
                    ))
                } else if selector == "ec853c7d" {
                    json!(format!("0x{}", word(86_400)))
                } else {
                    json!(format!("0x{}", word(0)))
                }
            }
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
async fn a_lost_chain_ack_after_an_accepted_hand_in_exits_8_with_the_signed_hash() {
    let api = MockServer::start().await;
    let node = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "under_review",
            "review_deadline": "2027-01-15T08:00:00Z",
            "escrow_id": ESCROW_ID,
            "settlement_domain": {"chain_id": 42431, "verifying_contract": CONTRACT},
        })))
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "networks": {"testnet": {
                "chain_id": 42431,
                "rpc_url": format!("{}/rpc", api.uri()),
                "wss_url": null,
                "explorer_url": "https://explore.testnet.tempo.xyz",
            }}
        })))
        .mount(&api)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/submit")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true, "task_id": TASK_ID, "status": "under_review",
            "message": "submitted",
            "evaluation": {"passed": true, "criteria_results": [], "evaluated_at": "2026-04-13T21:00:00Z"},
        })))
        .mount(&api)
        .await;
    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().unwrap();
    taskfast_agent::keystore::save_signer(&signer, &tmp.path().join("wallet.json"), "pw").unwrap();
    std::fs::write(tmp.path().join("pw"), b"pw").unwrap();
    let raws = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .respond_with(Node {
            worker: format!("{:#x}", signer.address()),
            get_escrow_selector: hex::encode(
                &taskfast_agent::chain::get_escrow_calldata(ESCROW_ID.parse::<B256>().unwrap())
                    [..4],
            ),
            raws: raws.clone(),
        })
        .mount(&node)
        .await;
    let (api_base, node_url, home) = (api.uri(), node.uri(), tmp.path().to_path_buf());

    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&home)
            .env_clear()
            .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
            .args(["--api-base", &api_base, "--api-key", "k"])
            .args(["task", "submit", TASK_ID, "--summary", "done"])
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
    .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(8),
        "{stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raws = raws.lock().unwrap();
    assert_eq!(raws.len(), 1, "{raws:?}");
    let local = format!(
        "{:#x}",
        alloy_primitives::keccak256(hex::decode(raws[0].trim_start_matches("0x")).unwrap())
    );
    let envelope: Value = serde_json::from_str(&stdout).expect("a JSON envelope");
    let error = &envelope["error"];
    assert_eq!(error["code"], "handed_in_clock_not_started", "{stdout}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(&local), "{message}");
    assert!(message.contains("Do not submit again"), "{message}");
    assert_eq!(error["partial"]["signed_tx_hash"], local, "{stdout}");
    assert_eq!(error["partial"]["operation"], "submit_work", "{stdout}");
    assert_eq!(
        error["partial"]["state"], "broadcast_unconfirmed",
        "{stdout}"
    );
}
