// SPDX-License-Identifier: MIT
//! `bond post` against a node that acknowledges the broadcast and never returns a receipt.

use std::path::PathBuf;
use std::time::Duration;

use alloy_signer_local::PrivateKeySigner;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::bond::{BondStakeSource, Command, PostArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::Environment;

const TASK_ID: &str = "00112233-4455-6677-8899-aabbccddeeff";
const TOKEN: &str = "0x0000000000000000000000000000000000000002";
const TASK_BOND: &str = "0x31de2fd7d1d4bfcfb3d2b4bfc30f6b46f2b55db2";
const HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

async fn read_request(tcp: &mut tokio::net::TcpStream) -> String {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = tcp.read(&mut chunk).await.unwrap();
        raw.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&raw).into_owned();
        if let Some(end) = text.find("\r\n\r\n") {
            let want = text[..end]
                .to_ascii_lowercase()
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap_or(0usize);
            if raw.len() >= end + 4 + want {
                return text[end + 4..].to_string();
            }
        }
        assert!(n > 0, "connection closed mid-request");
    }
}

async fn node_without_receipts() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let body = read_request(&mut tcp).await;
                let rpc: serde_json::Value = serde_json::from_str(&body).unwrap();
                let result = match rpc["method"].as_str().unwrap() {
                    "eth_chainId" | "eth_getTransactionCount" | "eth_gasPrice" => {
                        json!("0x1")
                    }
                    "eth_estimateGas" => json!("0x5208"),
                    "eth_call" => json!(format!("0x{:064x}", 10_000_000u64)),
                    "eth_sendRawTransaction" => json!(HASH),
                    _ => serde_json::Value::Null,
                };
                let body = json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string();
                let _ = tcp
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });
    url
}

#[tokio::test]
async fn an_unobserved_post_receipt_reports_the_hash_and_sends_no_stake_report() {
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
    let password: PathBuf = tmp.path().join("pw");
    std::fs::write(&password, b"pw").unwrap();
    let node = node_without_receipts().await;
    let ctx = Ctx {
        api_key: Some("k".into()),
        environment: Environment::Local,
        api_base: Some(server.uri()),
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
        keystore: Some(keystore.display().to_string()),
        wallet_password_file: Some(password),
        wallet_address: None,
        rpc_url: Some(node),
        skip_allowance_check: true,
        receipt_timeout: Some(Duration::from_secs(3)),
        verify_timeout: Some(Duration::ZERO),
    };

    let err = taskfast_cli::cmd::bond::run(&ctx, Command::Post(args))
        .await
        .expect_err("a post whose receipt is never seen is not a success");

    let message = err.to_string();
    assert!(matches!(err, CmdError::Server(_)), "{message}");
    assert!(message.contains(HASH), "{message}");
    assert!(message.contains("report that same hash"), "{message}");
    assert!(message.contains("#report-only-bond-recovery"), "{message}");
    let reports = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/stake/report"))
        .count();
    assert_eq!(reports, 0);
}
