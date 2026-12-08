// SPDX-License-Identifier: MIT
//! `task cancel` recovery output as the real binary prints it: a cancel the
//! server accepted whose `refund` send is unconfirmed exits 10 with the signed
//! hash, and `--quiet` prints only the fixed notice on stderr.

use std::process::Output;
use std::sync::{Arc, Mutex};

use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_agent::chain::get_escrow_calldata;

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";
const ESCROW_ID: &str = "0xabababababababababababababababababababababababababababababababab";
const CONTRACT: &str = "0x0000000000000000000000000000000000000001";

#[derive(Clone, Copy)]
enum Ack {
    Hash,
    GatewayTimeout,
}

struct Node {
    ack: Ack,
    poster: String,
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
                let get_escrow = hex::encode(&get_escrow_calldata(escrow_id())[..4]);
                assert_eq!(selector, get_escrow, "unexpected eth_call {data}");
                let poster = self.poster.trim_start_matches("0x");
                let words = format!(
                    "{}{poster}{}{:064x}",
                    "00".repeat(12),
                    "00".repeat(32 * 6),
                    1
                );
                json!(format!("0x{words}"))
            }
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
            "eth_getTransactionReceipt" => Value::Null,
            other => panic!("unexpected rpc method {other}"),
        };
        ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
    }
}

fn escrow_id() -> alloy_primitives::B256 {
    ESCROW_ID.parse().unwrap()
}

struct Fixture {
    api: MockServer,
    node: MockServer,
    raws: Arc<Mutex<Vec<String>>>,
    tmp: tempfile::TempDir,
    address: String,
}

async fn fixture(ack: Ack) -> Fixture {
    let api = MockServer::start().await;
    let node = MockServer::start().await;
    let raws = Arc::new(Mutex::new(Vec::new()));
    let signer = PrivateKeySigner::random();
    let address = format!("{:#x}", signer.address());
    Mock::given(method("POST"))
        .respond_with(Node {
            ack,
            poster: address.clone(),
            raws: raws.clone(),
        })
        .mount(&node)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/cancel")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "cancelled",
        })))
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/payment/refund")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "payment_id": "00000000-0000-0000-0000-0000000000bb",
            "payment_status": "refund_pending",
            "escrow_id": ESCROW_ID,
            "task_escrow_contract": CONTRACT,
            "chain_id": 42431,
            "refund_requested_at": null,
            "refund_delay_seconds": 604_800,
            "executable_at": null,
            "next_step": "request",
        })))
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "networks": {"testnet": {
                "chain_id": 42431,
                "rpc_url": node.uri(),
                "wss_url": null,
                "explorer_url": "https://explore.testnet.tempo.xyz",
            }}
        })))
        .mount(&api)
        .await;
    let tmp = tempfile::tempdir().unwrap();
    taskfast_agent::keystore::save_signer(&signer, &tmp.path().join("wallet.json"), "pw").unwrap();
    std::fs::write(tmp.path().join("pw"), b"pw").unwrap();
    Fixture {
        api,
        node,
        raws,
        tmp,
        address,
    }
}

impl Fixture {
    fn local_hash(&self) -> String {
        let raws = self.raws.lock().unwrap();
        assert_eq!(raws.len(), 1, "exactly one broadcast: {raws:?}");
        let raw = hex::decode(raws[0].trim_start_matches("0x")).unwrap();
        format!("{:#x}", alloy_primitives::keccak256(raw))
    }

    async fn cancel(&self, quiet: bool, extra: Vec<String>) -> Output {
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
            command.args(["task", "cancel", TASK_ID]).args(extra).args([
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

#[tokio::test]
async fn under_quiet_a_lost_ack_prints_only_the_fixed_notice_and_the_signed_hash() {
    let fx = fixture(Ack::GatewayTimeout).await;

    let out = fx.cancel(true, vec![]).await;

    assert_eq!(out.status.code(), Some(10), "{out:?}");
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&fx.local_hash()), "{stderr}");
    assert!(stderr.contains("UNCONFIRMED"), "{stderr}");
    assert!(stderr.contains("check only that transaction"), "{stderr}");
    assert!(
        stderr.contains(&format!("taskfast escrow refund {TASK_ID}")),
        "{stderr}"
    );
}

#[tokio::test]
async fn a_cancel_whose_receipt_never_arrives_exits_10_with_the_signed_hash() {
    let fx = fixture(Ack::Hash).await;

    let out = fx
        .cancel(false, vec!["--receipt-timeout".into(), "2s".into()])
        .await;

    assert_eq!(out.status.code(), Some(10), "{out:?}");
    let stdout: Value = serde_json::from_slice(&out.stdout).unwrap();
    let error = &stdout["error"];
    assert_eq!(error["code"], "cancelled_refund_not_requested", "{stdout}");
    assert_eq!(error["partial"]["state"], "receipt_unobserved", "{stdout}");
    assert_eq!(
        error["partial"]["signed_tx_hash"],
        fx.local_hash(),
        "{stdout}"
    );
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("UNCONFIRMED"), "{message}");
}
