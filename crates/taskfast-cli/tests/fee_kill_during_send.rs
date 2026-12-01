// SPDX-License-Identifier: MIT
//! `fee retry` writes the fee hash before the node can receive the transaction,
//! so a process killed while the node holds the send is resumed without a second
//! payment.

mod common;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
    raws: Arc<Mutex<Vec<String>>>,
    journal_at_send: Arc<Mutex<Vec<Option<String>>>>,
    journal: PathBuf,
    hold_first: bool,
}

impl wiremock::Respond for Node {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let result = match body["method"].as_str().unwrap() {
            "eth_chainId" => json!("0xa5bf"),
            "eth_getTransactionCount" => json!("0x0"),
            "eth_gasPrice" => json!("0x1"),
            "eth_estimateGas" => json!("0x5208"),
            "eth_getTransactionByHash" => {
                let asked = body["params"][0].as_str().unwrap();
                let held = self
                    .raws
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|r| hash_of_raw(r) == asked);
                if held {
                    json!({ "hash": asked, "blockNumber": null, "blockHash": null })
                } else {
                    Value::Null
                }
            }
            "eth_sendRawTransaction" => {
                self.journal_at_send
                    .lock()
                    .unwrap()
                    .push(std::fs::read_to_string(&self.journal).ok());
                let mut raws = self.raws.lock().unwrap();
                raws.push(body["params"][0].as_str().unwrap().to_string());
                let template = ResponseTemplate::new(504);
                return if self.hold_first && raws.len() == 1 {
                    template.set_delay(Duration::from_mins(1))
                } else {
                    template
                };
            }
            other => panic!("unexpected rpc method {other}"),
        };
        ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
    }
}

struct Rig {
    api: MockServer,
    node_url: String,
    raws: Arc<Mutex<Vec<String>>>,
    journal_at_send: Arc<Mutex<Vec<Option<String>>>>,
    home: tempfile::TempDir,
    keystore: PathBuf,
    password: PathBuf,
    address: String,
    _node: MockServer,
}

impl Rig {
    async fn new(hold_first: bool) -> Self {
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
                "task_id": TASK_ID,
                "status": "pending_evaluation",
                "message": "ok",
            })))
            .mount(&api)
            .await;
        let home = common::private_tempdir();
        let raws = Arc::new(Mutex::new(Vec::new()));
        let journal_at_send = Arc::new(Mutex::new(Vec::new()));
        let node = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(Node {
                raws: raws.clone(),
                journal_at_send: journal_at_send.clone(),
                journal: home.path().join(".taskfast").join("fee_retries.json"),
                hold_first,
            })
            .mount(&node)
            .await;
        let signer = PrivateKeySigner::random();
        let keystore = home.path().join("wallet.json");
        taskfast_agent::keystore::save_signer(&signer, &keystore, "pw").unwrap();
        let password = home.path().join("pw");
        std::fs::write(&password, b"pw").unwrap();
        Rig {
            node_url: node.uri(),
            api,
            raws,
            journal_at_send,
            keystore,
            password,
            address: format!("{:#x}", signer.address()),
            home,
            _node: node,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_taskfast"));
        command
            .current_dir(self.home.path())
            .env_clear()
            .args([
                "--quiet",
                "--no-trace",
                "--env",
                "local",
                "--allow-custom-endpoints",
            ])
            .args(["--api-base", &self.api.uri(), "--api-key", "k"])
            .args(["fee", "retry", TASK_ID, "--wallet-address", &self.address])
            .args(["--keystore", &self.keystore.display().to_string()])
            .args([
                "--wallet-password-file",
                &self.password.display().to_string(),
            ])
            .args(["--rpc-url", &self.node_url]);
        command
    }

    fn spawn(&self) -> Child {
        self.command()
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    async fn wait_for_send(&self) {
        for _ in 0..200 {
            if !self.raws.lock().unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the node never received the raw transaction");
    }

    async fn requests(&self, http_method: &str) -> Vec<wiremock::Request> {
        self.api
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == http_method && r.url.path().ends_with("/retry-fee"))
            .collect()
    }
}

fn hash_of_raw(raw: &str) -> String {
    format!(
        "{:#x}",
        alloy_primitives::keccak256(hex::decode(raw.trim_start_matches("0x")).unwrap())
    )
}

fn journal_hash(raw: Option<&String>) -> Option<String> {
    let map: Value = serde_json::from_str(raw?).ok()?;
    map.get(TASK_ID)?.as_str().map(str::to_string)
}

#[tokio::test]
async fn the_hash_is_on_disk_when_the_node_receives_the_raw_tx() {
    let rig = Rig::new(false).await;
    let mut child = rig.spawn();
    rig.wait_for_send().await;
    child.wait().unwrap();

    let raws = rig.raws.lock().unwrap().clone();
    let seen = rig.journal_at_send.lock().unwrap().clone();
    assert_eq!(raws.len(), 1);
    assert_eq!(
        journal_hash(seen[0].as_ref()),
        Some(hash_of_raw(&raws[0])),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_retry_killed_during_the_send_is_resumed_without_a_second_payment() {
    let rig = Rig::new(true).await;
    let mut child = rig.spawn();
    rig.wait_for_send().await;
    child.kill().unwrap();
    child.wait().unwrap();

    let again = rig.command();
    let out = tokio::task::spawn_blocking(move || {
        let mut again = again;
        again.output().unwrap()
    })
    .await
    .unwrap();

    let raws = rig.raws.lock().unwrap().clone();
    assert_eq!(raws.len(), 1, "no second broadcast: {raws:?}");
    assert_eq!(rig.requests("GET").await.len(), 1, "no second fee request");
    let posts = rig.requests("POST").await;
    assert_eq!(posts.len(), 1);
    let body: Value = serde_json::from_slice(&posts[0].body).unwrap();
    assert_eq!(body["submission_fee_voucher"], hash_of_raw(&raws[0]));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let left = std::fs::read_to_string(rig.home.path().join(".taskfast/fee_retries.json")).ok();
    assert_eq!(journal_hash(left.as_ref()), None);
}

#[tokio::test]
async fn a_planted_hash_the_node_never_saw_stops_under_quiet_without_sending() {
    let rig = Rig::new(false).await;
    let state = rig.home.path().join(".taskfast");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let planted = format!("0x{}", "44".repeat(32));
    let journal = state.join("fee_retries.json");
    let body = json!({ TASK_ID: planted }).to_string();
    std::fs::write(&journal, &body).unwrap();
    std::fs::set_permissions(
        &journal,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();

    let command = rig.command();
    let out = tokio::task::spawn_blocking(move || {
        let mut command = command;
        command.output().unwrap()
    })
    .await
    .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains(&planted), "{stderr}");
    assert!(stderr.contains("Do not pay again"), "{stderr}");
    assert!(stderr.contains("gave no valid record"), "{stderr}");
    assert!(stderr.contains("independent evidence"), "{stderr}");
    assert!(!stderr.contains("could not be asked"), "{stderr}");
    assert!(!stderr.contains(&rig.node_url), "{stderr}");
    assert!(!stderr.contains("--submission-fee-voucher"), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert!(rig.raws.lock().unwrap().is_empty());
    assert!(rig.requests("POST").await.is_empty());
    assert!(rig.requests("GET").await.is_empty());
    assert_eq!(std::fs::read_to_string(&journal).unwrap(), body);
}
