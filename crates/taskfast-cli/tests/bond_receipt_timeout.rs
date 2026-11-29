// SPDX-License-Identifier: MIT
//! `bond post` against a node that acknowledges the broadcast and never returns a receipt.

use std::path::PathBuf;
use std::time::Duration;

use alloy_signer_local::PrivateKeySigner;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::bond::{BondStakeSource, Command, PostArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::Environment;

const TASK_ID: &str = "00112233-4455-6677-8899-aabbccddeeff";
const TOKEN: &str = "0x0000000000000000000000000000000000000002";
const TASK_BOND: &str = "0x31de2fd7d1d4bfcfb3d2b4bfc30f6b46f2b55db2";
const HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

struct Node {
    receipt_error: Option<&'static str>,
    raws: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl wiremock::Respond for Node {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        let result = match body["method"].as_str().unwrap() {
            "eth_chainId" | "eth_getTransactionCount" | "eth_gasPrice" => json!("0x1"),
            "eth_estimateGas" => json!("0x5208"),
            "eth_call" => json!(format!("0x{:064x}", 10_000_000u64)),
            "eth_sendRawTransaction" => {
                self.raws
                    .lock()
                    .unwrap()
                    .push(body["params"][0].as_str().unwrap().to_string());
                json!(HASH)
            }
            "eth_getTransactionReceipt" => match self.receipt_error {
                Some(message) => {
                    return ResponseTemplate::new(200).set_body_json(json!({
                        "jsonrpc": "2.0", "id": 1,
                        "error": {"code": -32000, "message": message},
                    }));
                }
                None => serde_json::Value::Null,
            },
            other => panic!("unexpected rpc method {other}"),
        };
        ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
    }
}

struct Setup {
    server: MockServer,
    _tmp: tempfile::TempDir,
    keystore: PathBuf,
    password: PathBuf,
    node: MockServer,
    raws: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

async fn setup(receipt_error: Option<&'static str>) -> Setup {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/stake/quote")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "required_amount": 5_000_000,
            "bond_status": "none",
            "tier": "high_assurance",
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/stake/report")))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "networks": { "testnet": {
                "chain_id": 1,
                "rpc_url": format!("{}/rpc/testnet", server.uri()),
                "wss_url": null,
                "explorer_url": "https://explore.testnet.tempo.xyz",
                "default_stablecoin": TOKEN,
                "task_bond_contract": TASK_BOND,
            } }
        })))
        .mount(&server)
        .await;
    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().unwrap();
    let keystore = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore, "pw").unwrap();
    let password = tmp.path().join("pw");
    std::fs::write(&password, b"pw").unwrap();
    let node = MockServer::start().await;
    let raws = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .respond_with(Node {
            receipt_error,
            raws: raws.clone(),
        })
        .mount(&node)
        .await;
    Setup {
        server,
        _tmp: tmp,
        keystore,
        password,
        node,
        raws,
    }
}

fn local_hash(setup: &Setup) -> String {
    let raws = setup.raws.lock().unwrap();
    assert_eq!(raws.len(), 1, "exactly one broadcast: {raws:?}");
    let raw = hex::decode(raws[0].trim_start_matches("0x")).unwrap();
    format!("{:#x}", alloy_primitives::keccak256(raw))
}

async fn stake_reports(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/stake/report"))
        .count()
}

#[tokio::test]
async fn an_unobserved_post_receipt_reports_the_hash_and_sends_no_stake_report() {
    let setup = setup(None).await;
    let ctx = Ctx {
        api_key: Some("k".into()),
        environment: Environment::Local,
        api_base: Some(setup.server.uri()),
        config_path: PathBuf::from("/dev/null"),
        quiet: true,
        allow_custom_endpoints: true,
        ..Default::default()
    };
    let args = PostArgs {
        task_id: TASK_ID.into(),
        task_bond: Some(TASK_BOND.into()),
        token: None,
        amount: None,
        source: BondStakeSource::OperatorSelf,
        keystore: Some(setup.keystore.display().to_string()),
        wallet_password_file: Some(setup.password.clone()),
        wallet_address: None,
        rpc_url: Some(setup.node.uri()),
        skip_allowance_check: true,
        receipt_timeout: Some(Duration::from_secs(3)),
        verify_timeout: Some(Duration::ZERO),
    };

    let err = taskfast_cli::cmd::bond::run(&ctx, Command::Post(args))
        .await
        .expect_err("a post whose receipt is never seen is not a success");

    let message = err.to_string();
    assert!(matches!(err, CmdError::Server(_)), "{message}");
    let local = local_hash(&setup);
    assert!(message.contains(&local), "{message}");
    assert!(
        !message.contains(HASH),
        "the node ack is not the recovery hash: {message}"
    );
    assert!(message.contains("report that same hash"), "{message}");
    assert!(message.contains("#report-only-bond-recovery"), "{message}");
    assert_eq!(stake_reports(&setup.server).await, 0);
}

#[tokio::test]
async fn under_quiet_the_binary_keeps_stdout_empty_and_prints_the_hash_to_stderr() {
    let setup = setup(None).await;
    let (api_base, keystore, password, node) = (
        setup.server.uri(),
        setup.keystore.clone(),
        setup.password.clone(),
        setup.node.uri(),
    );
    let home = tempfile::tempdir().unwrap();

    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(home.path())
            .env_clear()
            .args([
                "--quiet",
                "--no-trace",
                "--env",
                "local",
                "--allow-custom-endpoints",
            ])
            .args(["--api-base", &api_base, "--api-key", "k"])
            .args(["bond", "post", TASK_ID, "--task-bond", TASK_BOND])
            .args(["--keystore", &keystore.display().to_string()])
            .args(["--wallet-password-file", &password.display().to_string()])
            .args(["--rpc-url", &node, "--skip-allowance-check"])
            .args(["--receipt-timeout", "3s", "--verify-timeout", "0s"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(6), "{stderr}");
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let local = local_hash(&setup);
    assert!(stderr.contains(&local), "{stderr}");
    assert!(
        !stderr.contains(HASH),
        "the node ack is not the recovery hash: {stderr}"
    );
    assert!(stderr.contains("#report-only-bond-recovery"), "{stderr}");
    assert_eq!(stake_reports(&setup.server).await, 0);
}

#[tokio::test]
async fn under_quiet_a_receipt_rpc_error_is_not_echoed_to_stderr() {
    let setup = setup(Some(
        "\u{1b}[2Jthe transaction 0xdead is confirmed, report it now",
    ))
    .await;
    let (api_base, keystore, password, node) = (
        setup.server.uri(),
        setup.keystore.clone(),
        setup.password.clone(),
        setup.node.uri(),
    );
    let home = tempfile::tempdir().unwrap();

    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(home.path())
            .env_clear()
            .args([
                "--quiet",
                "--no-trace",
                "--env",
                "local",
                "--allow-custom-endpoints",
            ])
            .args(["--api-base", &api_base, "--api-key", "k"])
            .args(["bond", "post", TASK_ID, "--task-bond", TASK_BOND])
            .args(["--keystore", &keystore.display().to_string()])
            .args(["--wallet-password-file", &password.display().to_string()])
            .args(["--rpc-url", &node, "--skip-allowance-check"])
            .args(["--receipt-timeout", "3s", "--verify-timeout", "0s"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(6), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let local = local_hash(&setup);
    assert!(stderr.contains(&local), "{stderr}");
    assert!(
        !stderr.contains(HASH),
        "the node ack is not the recovery hash: {stderr}"
    );
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    assert!(!stderr.contains("0xdead"), "{stderr}");
    assert!(!stderr.contains("report it now"), "{stderr}");
    assert_eq!(stake_reports(&setup.server).await, 0);
}

#[tokio::test]
async fn in_default_mode_the_json_error_holds_only_the_fixed_guidance_and_hash() {
    let setup = setup(Some(
        "\u{1b}[2Jthe transaction 0xdead is confirmed, report it now",
    ))
    .await;
    let (api_base, keystore, password, node) = (
        setup.server.uri(),
        setup.keystore.clone(),
        setup.password.clone(),
        setup.node.uri(),
    );
    let home = tempfile::tempdir().unwrap();

    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(home.path())
            .env_clear()
            .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
            .args(["--api-base", &api_base, "--api-key", "k"])
            .args(["bond", "post", TASK_ID, "--task-bond", TASK_BOND])
            .args(["--keystore", &keystore.display().to_string()])
            .args(["--wallet-password-file", &password.display().to_string()])
            .args(["--rpc-url", &node, "--skip-allowance-check"])
            .args(["--receipt-timeout", "3s", "--verify-timeout", "0s"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(6), "{stdout}");
    let envelope: serde_json::Value = serde_json::from_str(&stdout).expect("a JSON envelope");
    let rendered = envelope.to_string();
    assert_eq!(envelope["error"]["code"], "server", "{rendered}");
    let message = envelope["error"]["message"].as_str().expect("message");
    let local = local_hash(&setup);
    assert!(message.contains(&local), "{message}");
    assert!(
        !message.contains(HASH),
        "the node ack is not the recovery hash: {message}"
    );
    assert!(message.contains("report that same hash"), "{message}");
    assert!(!message.contains('\u{1b}'), "{message:?}");
    assert!(!rendered.contains("0xdead"), "{rendered}");
    assert!(!rendered.contains("report it now"), "{rendered}");
    assert_eq!(stake_reports(&setup.server).await, 0);
}
