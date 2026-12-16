// SPDX-License-Identifier: MIT
//! A bond post whose quote poll gets no request id keeps the report's id.

use std::path::PathBuf;
use std::sync::Arc;

use alloy_primitives::{Address, U256};
use alloy_signer_local::PrivateKeySigner;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::bond::{BondStakeSource, Command, PostArgs};
use taskfast_cli::cmd::Ctx;
use taskfast_cli::tempo_session::{register_mock_rpc, MockTempoRpc};
use taskfast_cli::Environment;

const TASK_ID: &str = "00112233-4455-6677-8899-aabbccddeeff";
const TOKEN: &str = "0x0000000000000000000000000000000000000002";
const TASK_BOND: &str = "0x31de2fd7d1d4bfcfb3d2b4bfc30f6b46f2b55db2";
const CHAIN_ID: u64 = 42_431;

#[tokio::test]
async fn a_headerless_quote_poll_keeps_the_report_request_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "networks": { "testnet": {
                "chain_id": CHAIN_ID,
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
    let mock = Arc::new(MockTempoRpc::new());
    mock.set_chain_id(CHAIN_ID);
    mock.set_balance(
        TOKEN.parse::<Address>().unwrap(),
        signer.address(),
        U256::from(5_000_000u64),
    );
    register_mock_rpc(&format!("{}/rpc/testnet", server.uri()), mock);
    let quote = |status: &str| {
        ResponseTemplate::new(200).set_body_json(json!({
            "required_amount": 5_000_000,
            "bond_status": status,
            "tier": "high_assurance",
        }))
    };
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/stake/quote")))
        .respond_with(quote("posting"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/stake/quote")))
        .respond_with(quote("posted"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/stake/report")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-request-id", "report-request-id")
                .set_body_json(json!({
                    "task_id": TASK_ID, "status": "posted", "verification": "pending",
                })),
        )
        .mount(&server)
        .await;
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
        rpc_url: None,
        skip_allowance_check: false,
        receipt_timeout: None,
        verify_timeout: Some(std::time::Duration::from_secs(5)),
    };

    let envelope = taskfast_cli::cmd::bond::run(&ctx, Command::Post(args))
        .await
        .expect("bond posted");

    assert_eq!(
        serde_json::to_value(&envelope).unwrap()["data"]["bond_status"],
        "posted"
    );
    assert_eq!(
        taskfast_client::take_last_corr().as_deref(),
        Some("report-request-id")
    );
}
