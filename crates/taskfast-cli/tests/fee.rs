// SPDX-License-Identifier: MIT
//! End-to-end tests for `taskfast fee retry` (the voucher-carrying and
//! wallet-signing successor of `task retry-fee`) and for the old command's
//! redirect. wiremock serves the API; the chain is the in-memory
//! [`MockTempoRpc`], behind the deployment's proxy or a `--rpc-url`.

use std::sync::Arc;

use alloy_primitives::Address;
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{body_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod common;

use taskfast_cli::tempo_session::{register_mock_rpc, MockTempoRpc};

use taskfast_cli::cmd::fee::{run, Command, RetryArgs};
use taskfast_cli::cmd::task::{self, IdOnlyArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::{Envelope, Environment};

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";
const VOUCHER: &str = "0xdeadbeef";
const TOKEN_ADDR: &str = "0x20c0000000000000000000000000000000000000";
const RECIPIENT: &str = "0x9999999999999999999999999999999999999999";
const AMOUNT: &str = "250000";
const MEMO_TEXT: &str =
    "submission_fee_retry: task 00000000-0000-0000-0000-0000000000aa replaces 123";
const MEMO_HASH: &str = "0x1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";

fn ctx_for(server: &MockServer) -> Ctx {
    Ctx {
        api_key: Some("test-key".into()),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: std::path::PathBuf::from("/dev/null"),
        dry_run: false,
        quiet: true,
        ..Default::default()
    }
}

fn state_dir(ctx: &mut Ctx) -> tempfile::TempDir {
    let dir = common::private_tempdir();
    ctx.config_path = dir.path().join("config.json");
    dir
}

fn partial_parts(err: CmdError) -> (CmdError, taskfast_cli::partial::Recovery) {
    match err {
        CmdError::Partial(p) => (p.source, p.recovery),
        other => panic!("expected Partial, got {other:?}"),
    }
}

fn envelope_value(env: &Envelope) -> serde_json::Value {
    serde_json::to_value(env).expect("serialize envelope")
}

fn retry_with_voucher(voucher: &str) -> Command {
    Command::Retry(RetryArgs {
        task_id: TASK_ID.into(),
        submission_fee_voucher: Some(voucher.into()),
        discard_saved_voucher: None,
        wallet_address: None,
        keystore: None,
        wallet_password_file: None,
        rpc_url: None,
    })
}

fn retry_wallet(
    keystore: &str,
    pw_file: &str,
    wallet_addr: &str,
    rpc_url: Option<String>,
) -> Command {
    Command::Retry(RetryArgs {
        task_id: TASK_ID.into(),
        submission_fee_voucher: None,
        discard_saved_voucher: None,
        wallet_address: Some(wallet_addr.into()),
        keystore: Some(keystore.into()),
        wallet_password_file: Some(std::path::PathBuf::from(pw_file)),
        rpc_url,
    })
}

fn sample_calldata() -> String {
    use alloy_sol_types::SolCall;
    let call = taskfast_cli::cmd::fee::transferWithMemoCall {
        to: RECIPIENT.parse().unwrap(),
        amount: alloy_primitives::U256::from(250000),
        memo_hash: MEMO_HASH.parse().unwrap(),
    };
    format!("0x{}", hex::encode(call.abi_encode()))
}

struct TestWallet {
    _tmp: tempfile::TempDir,
    keystore_path: String,
    password_path: String,
    address: String,
}

fn create_test_wallet() -> TestWallet {
    let signer = PrivateKeySigner::random();
    let address = format!("{:#x}", signer.address());
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("save keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").expect("write pw");
    TestWallet {
        _tmp: tmp,
        keystore_path: keystore_path.to_str().unwrap().to_string(),
        password_path: password_path.to_str().unwrap().to_string(),
        address,
    }
}

/// A fresh `--rpc-url` served by an in-memory testnet node.
fn testnet_node() -> (String, Arc<MockTempoRpc>) {
    let url = format!("http://node-{}/rpc", uuid::Uuid::new_v4().simple());
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(42431);
    register_mock_rpc(&url, node.clone());
    (url, node)
}

async fn mock_task_status(server: &MockServer, next_action: Option<&str>, message: Option<&str>) {
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "title": "retry test",
            "status": "blocked_on_submission_fee_debt",
            "submission_fee_status": if next_action.is_some() { "failed" } else { "pending_confirmation" },
            "actionable": false,
            "blocked_reason": "submission_fee_debt",
            "next_action": next_action,
            "message": message,
        })))
        .mount(server)
        .await;
}

async fn mock_payment_data(server: &MockServer, token_address: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(ResponseTemplate::new(200).set_body_json(payment_json(token_address)))
        .mount(server)
        .await;
}

fn payment_json(token_address: &str) -> Value {
    json!({
        "token_address": token_address,
        "recipient": RECIPIENT,
        "amount": AMOUNT,
        "memo_text": MEMO_TEXT,
        "memo_hash": MEMO_HASH,
        "payload_to_sign": sample_calldata(),
    })
}

async fn error_with_status(status: u16, code: &str) -> CmdError {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(ResponseTemplate::new(status).set_body_json(json!({
            "error": code,
            "message": "server says no",
        })))
        .mount(&server)
        .await;
    run(&ctx_for(&server), retry_with_voucher(VOUCHER))
        .await
        .expect_err("server refusal must surface")
}

#[tokio::test]
async fn fee_retry_sends_voucher_unchanged_in_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .and(body_json(json!({ "submission_fee_voucher": VOUCHER })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "status": "pending_evaluation",
            "message": "Submission fee charge re-attempted",
        })))
        .expect(1)
        .mount(&server)
        .await;

    let env = run(&ctx_for(&server), retry_with_voucher(VOUCHER))
        .await
        .expect("ok");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["task_id"], TASK_ID);
    assert_eq!(v["data"]["status"], "pending_evaluation");
}

#[tokio::test]
async fn fee_retry_signs_and_broadcasts_when_voucher_omitted() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();
    let wallet = create_test_wallet();

    mock_task_status(&api_server, Some("retry_submission_fee"), None).await;
    mock_payment_data(&api_server, TOKEN_ADDR).await;

    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "status": "pending_evaluation",
            "message": "Submission fee charge re-attempted",
        })))
        .expect(1)
        .mount(&api_server)
        .await;

    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        Some(rpc_url),
    );
    let mut ctx = ctx_for(&api_server);
    let _state = state_dir(&mut ctx);
    ctx.allow_custom_endpoints = true;

    let env = run(&ctx, cmd).await.expect("fee retry succeeded");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["task_id"], TASK_ID);
    assert_eq!(v["data"]["status"], "pending_evaluation");

    // One broadcast: the fee token is the target (NOT the recipient), the
    // calldata is the server's payload verbatim, and it is signed for the
    // node's chain. Its hash is the voucher the server received.
    let sent = node.sent_transactions();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].0,
        TOKEN_ADDR.parse::<Address>().unwrap(),
        "target of transaction must be allowlisted fee token, NOT recipient"
    );
    let expected_calldata = hex::decode(sample_calldata().strip_prefix("0x").unwrap()).unwrap();
    assert_eq!(
        sent[0].1.as_ref(),
        expected_calldata.as_slice(),
        "calldata must match payload_to_sign exactly"
    );
    assert_eq!(node.broadcast_chain_ids(), [Some(42431)]);
    let tx_hash_hex = format!("{:#x}", node.tx_hashes()[0]);
    assert_eq!(v["data"]["submission_fee_voucher"], tx_hash_hex);
    let retries: Vec<Value> = api_server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/retry-fee"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0]["submission_fee_voucher"], tx_hash_hex);
}

#[tokio::test]
async fn fee_retry_sends_nothing_when_server_reports_retry_not_needed() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();
    let wallet = create_test_wallet();

    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "retry_not_needed",
            "message": "Task is not awaiting fee retry",
        })))
        .mount(&api_server)
        .await;

    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        Some(rpc_url),
    );
    let mut ctx = ctx_for(&api_server);
    let state = state_dir(&mut ctx);
    ctx.allow_custom_endpoints = true;

    let err = run(&ctx, cmd).await.expect_err("should refuse");
    assert!(journal_in(state.path()).is_empty());
    match err {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "retry_not_needed");
            assert!(
                message.contains("Task is not awaiting fee retry"),
                "expected server reason, got {message}"
            );
        }
        other => panic!("expected Validation error, got {other:?}"),
    }

    assert!(
        node.request_count() == 0,
        "zero node requests must be made when server returns retry_not_needed"
    );
}

async fn mount_network_config_mock(server: &MockServer) -> Arc<MockTempoRpc> {
    mount_network_config_mock_on(server, 42431).await
}

/// Advertise a `testnet` entry on `chain_id`, served by a node on the same
/// chain registered under the proxy URL.
async fn mount_network_config_mock_on(server: &MockServer, chain_id: u64) -> Arc<MockTempoRpc> {
    let uri = server.uri();
    let payload = json!({
        "networks": {
            "testnet": {
                "chain_id": chain_id,
                "rpc_url": format!("{uri}/rpc/testnet"),
                "wss_url": "wss://testnet.example.invalid",
                "explorer_url": "https://explorer-testnet.example.invalid",
                "default_stablecoin": "PathUSD"
            }
        }
    });
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(payload))
        .mount(server)
        .await;
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(chain_id);
    register_mock_rpc(&format!("{uri}/rpc/testnet"), node.clone());
    node
}

/// Through the proxy the node must be on the entry's chain, so an unknown chain
/// there is a `chain_id_mismatch`; the allowlist guard covers a deployment
/// that advertises the unknown chain itself.
#[tokio::test]
async fn fee_retry_guards_unknown_chain_id() {
    let api_server = MockServer::start().await;
    let wallet = create_test_wallet();

    let node = mount_network_config_mock_on(&api_server, 999_999).await;
    mock_task_status(&api_server, Some("retry_submission_fee"), None).await;
    mock_payment_data(&api_server, TOKEN_ADDR).await;

    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        None,
    );
    let mut ctx = ctx_for(&api_server);
    let _state = state_dir(&mut ctx);
    ctx.environment = Environment::Local;
    ctx.allow_custom_endpoints = false;

    let err = run(&ctx, cmd).await.expect_err("unknown chain should fail");
    match err {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "unknown_chain");
            assert!(message.contains("999999"), "{message}");
        }
        other => panic!("expected Validation unknown_chain, got {other:?}"),
    }
    assert!(node.sent_transactions().is_empty(), "never signed");
}

/// PathUSD has the same address on both L1s, so a proxy misrouted to the
/// other network's node passes the allowlist; the proxy route pins the
/// entry's chain id so it fails before anything is signed.
#[tokio::test]
async fn fee_retry_refuses_a_proxy_node_on_another_chain() {
    let api_server = MockServer::start().await;
    let wallet = create_test_wallet();

    let node = mount_network_config_mock(&api_server).await;
    node.set_chain_id(4217);
    mock_task_status(&api_server, Some("retry_submission_fee"), None).await;
    mock_payment_data(&api_server, TOKEN_ADDR).await;

    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        None,
    );
    let mut ctx = ctx_for(&api_server);
    let _state = state_dir(&mut ctx);
    ctx.environment = Environment::Local;

    let err = run(&ctx, cmd)
        .await
        .expect_err("mainnet node behind a testnet proxy");
    assert!(
        matches!(&err, CmdError::Validation { code, .. } if code == "chain_id_mismatch"),
        "{err:?}"
    );
    assert!(node.sent_transactions().is_empty(), "never signed");
}

#[tokio::test]
async fn fee_retry_guards_disallowed_fee_token() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();
    let wallet = create_test_wallet();

    mock_task_status(&api_server, Some("retry_submission_fee"), None).await;
    // An arbitrary token address not in the PathUSD allowlist
    let bad_token = "0x1111111111111111111111111111111111111111";
    mock_payment_data(&api_server, bad_token).await;

    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        Some(rpc_url),
    );
    let mut ctx = ctx_for(&api_server);
    let _state = state_dir(&mut ctx);
    ctx.allow_custom_endpoints = true;

    let err = run(&ctx, cmd).await.expect_err("bad token should fail");
    match err {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "fee_token_not_allowed");
            assert!(message.contains(bad_token), "{message}");
        }
        other => panic!("expected fee_token_not_allowed, got {other:?}"),
    }
    assert!(node.sent_transactions().is_empty(), "never signed");
}

/// gh#459: the dry run rehearses the real retry — one `eth_chainId` and the
/// wallet it would sign with — and submits nothing.
#[tokio::test]
async fn fee_retry_dry_run_prints_payment_data_after_the_node_check_and_submits_nothing() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();
    let wallet = create_test_wallet();

    mock_task_status(&api_server, Some("retry_submission_fee"), None).await;
    mock_payment_data(&api_server, TOKEN_ADDR).await;

    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        Some(rpc_url),
    );
    let mut ctx = ctx_for(&api_server);
    ctx.dry_run = true;
    ctx.allow_custom_endpoints = true;

    let env = run(&ctx, cmd).await.expect("dry-run succeeds");
    let v = envelope_value(&env);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["task_id"], TASK_ID);
    assert_eq!(v["data"]["token_address"], TOKEN_ADDR);
    assert!(v["data"].get("token").is_none());
    assert_eq!(v["data"]["recipient"], RECIPIENT);
    assert_eq!(v["data"]["amount"], AMOUNT);
    assert_eq!(v["data"]["memo_text"], MEMO_TEXT);
    assert_eq!(v["data"]["memo_hash"], MEMO_HASH);
    assert!(v["data"].get("memo").is_none());

    assert_eq!(node.request_count(), 1, "one eth_chainId, nothing else");
    assert!(node.sent_transactions().is_empty(), "nothing was signed");
    let posts = api_server
        .received_requests()
        .await
        .expect("request recording")
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .count();
    assert_eq!(posts, 0, "nothing was submitted");
}

#[tokio::test]
async fn fee_retry_server_500_after_broadcast_returns_typed_server_error() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();
    let wallet = create_test_wallet();

    mock_payment_data(&api_server, TOKEN_ADDR).await;

    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "error": "internal_server_error",
            "message": "database exploded",
        })))
        .mount(&api_server)
        .await;

    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        Some(rpc_url),
    );
    let mut ctx = ctx_for(&api_server);
    let _state = state_dir(&mut ctx);
    ctx.allow_custom_endpoints = true;

    let err = run(&ctx, cmd)
        .await
        .expect_err("500 after broadcast must error");
    assert_eq!(node.sent_transactions().len(), 1, "the broadcast happened");
    let (source, recovery) = partial_parts(err);
    match source {
        CmdError::Server(msg) => {
            assert!(msg.contains("database exploded"));
        }
        other => panic!("expected Server error, got {other:?}"),
    }
    assert_eq!(recovery.state, "voucher_submit_failed");
}

#[tokio::test]
async fn fee_retry_post_broadcast_server_409_preserves_error_code() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();
    let wallet = create_test_wallet();

    mock_payment_data(&api_server, TOKEN_ADDR).await;

    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "retry_in_progress",
            "message": "another retry holds the task",
        })))
        .mount(&api_server)
        .await;

    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        Some(rpc_url),
    );
    let mut ctx = ctx_for(&api_server);
    let _state = state_dir(&mut ctx);
    ctx.allow_custom_endpoints = true;

    let err = run(&ctx, cmd).await.expect_err("409 must fail");
    assert_eq!(node.sent_transactions().len(), 1, "the broadcast happened");
    let (source, _) = partial_parts(err);
    match source {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "retry_in_progress");
            assert!(message.contains("another retry holds the task"));
        }
        other => panic!("expected Validation retry_in_progress, got {other:?}"),
    }
}

#[tokio::test]
async fn fee_retry_reuses_pending_broadcast_tx_on_server_failure() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();
    let wallet = create_test_wallet();

    mock_payment_data(&api_server, TOKEN_ADDR).await;

    // First attempt: POST /retry-fee returns 500
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "error": "internal_server_error",
            "message": "database exploded",
        })))
        .up_to_n_times(1)
        .mount(&api_server)
        .await;

    let tmp_config = common::private_tempdir();
    let config_path = tmp_config.path().join("config.json");

    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        Some(rpc_url.clone()),
    );
    let mut ctx = ctx_for(&api_server);
    ctx.config_path = config_path.clone();
    ctx.allow_custom_endpoints = true;

    let err = run(&ctx, cmd).await.expect_err("first run must fail");
    let (source, _) = partial_parts(err);
    assert!(matches!(source, CmdError::Server(msg) if msg.contains("database exploded")));

    // Exactly one broadcast so far; its hash is the pending voucher.
    assert_eq!(node.sent_transactions().len(), 1);
    let tx_hash_hex = format!("{:#x}", node.tx_hashes()[0]);
    node_holds(&node, &tx_hash_hex);

    // Second attempt: server returns 200
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .and(body_json(json!({ "submission_fee_voucher": tx_hash_hex })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "status": "pending_evaluation",
            "message": "Submission fee charge re-attempted",
        })))
        .mount(&api_server)
        .await;

    let cmd2 = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        Some(rpc_url),
    );
    let env = run(&ctx, cmd2)
        .await
        .expect("second run must reuse tx and succeed");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["task_id"], TASK_ID);
    assert_eq!(v["data"]["submission_fee_voucher"], tx_hash_hex);

    // No second broadcast: the pending voucher was reused as-is.
    assert_eq!(
        node.sent_transactions().len(),
        1,
        "no second broadcast allowed!"
    );

    // Verify pending tx was cleared on success
    let store = ctx.state_store();
    let task_uuid = uuid::Uuid::parse_str(TASK_ID).unwrap();
    assert_eq!(store.get_pending_fee_retry(&task_uuid), None);
}

#[tokio::test]
async fn fee_retry_guards_calldata_recipient_mismatch() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();
    let wallet = create_test_wallet();

    use alloy_sol_types::SolCall;
    let attacker_recipient = "0x8888888888888888888888888888888888888888";
    let bad_call = taskfast_cli::cmd::fee::transferWithMemoCall {
        to: attacker_recipient.parse().unwrap(),
        amount: alloy_primitives::U256::from(250000),
        memo_hash: MEMO_HASH.parse().unwrap(),
    };
    let bad_calldata = format!("0x{}", hex::encode(bad_call.abi_encode()));

    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token_address": TOKEN_ADDR,
            "recipient": RECIPIENT,
            "amount": AMOUNT,
            "memo_text": MEMO_TEXT,
            "memo_hash": MEMO_HASH,
            "payload_to_sign": bad_calldata,
        })))
        .mount(&api_server)
        .await;

    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        Some(rpc_url),
    );
    let mut ctx = ctx_for(&api_server);
    let _state = state_dir(&mut ctx);
    ctx.allow_custom_endpoints = true;

    let err = run(&ctx, cmd)
        .await
        .expect_err("calldata mismatch must fail");
    match err {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "calldata_mismatch");
            assert!(message.contains("recipient"), "{message}");
        }
        other => panic!("expected calldata_mismatch, got {other:?}"),
    }

    assert_eq!(node.request_count(), 0, "never touched the chain");
}

#[tokio::test]
async fn fee_retry_empty_voucher_is_usage_error_without_http() {
    let server = MockServer::start().await;
    let err = run(&ctx_for(&server), retry_with_voucher("  "))
        .await
        .expect_err("empty");
    match err {
        CmdError::Usage(m) => assert!(m.contains("freshly signed"), "{m}"),
        other => panic!("expected Usage, got {other:?}"),
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn fee_retry_non_hex_voucher_is_usage_error_without_http() {
    let server = MockServer::start().await;
    let err = run(&ctx_for(&server), retry_with_voucher("not-hex"))
        .await
        .expect_err("non-hex");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn fee_retry_dry_run_with_voucher_prints_task_and_voucher_without_http() {
    let server = MockServer::start().await;
    let mut ctx = ctx_for(&server);
    ctx.dry_run = true;
    let env = run(&ctx, retry_with_voucher(VOUCHER))
        .await
        .expect("dry-run");
    let v = envelope_value(&env);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["task_id"], TASK_ID);
    assert_eq!(v["data"]["submission_fee_voucher"], VOUCHER);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn fee_retry_400_invalid_voucher_keeps_stable_code() {
    match error_with_status(400, "invalid_submission_fee_voucher").await {
        CmdError::Validation { code, .. } => assert_eq!(code, "invalid_submission_fee_voucher"),
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[tokio::test]
async fn fee_retry_409_retry_not_needed_keeps_stable_code() {
    match error_with_status(409, "retry_not_needed").await {
        CmdError::Validation { code, .. } => assert_eq!(code, "retry_not_needed"),
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[tokio::test]
async fn fee_retry_409_retry_in_progress_keeps_stable_code() {
    match error_with_status(409, "retry_in_progress").await {
        CmdError::Validation { code, .. } => assert_eq!(code, "retry_in_progress"),
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[tokio::test]
async fn fee_retry_409_fee_executed_unmatched_keeps_stable_code() {
    match error_with_status(409, "fee_executed_unmatched").await {
        CmdError::Validation { code, .. } => assert_eq!(code, "fee_executed_unmatched"),
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[tokio::test]
async fn fee_retry_403_is_auth() {
    assert!(matches!(
        error_with_status(403, "forbidden").await,
        CmdError::Auth(_)
    ));
}

#[tokio::test]
async fn fee_retry_bad_uuid_is_usage_error_without_http() {
    let server = MockServer::start().await;
    let err = run(
        &ctx_for(&server),
        Command::Retry(RetryArgs {
            task_id: "bad".into(),
            submission_fee_voucher: Some(VOUCHER.into()),
            discard_saved_voucher: None,
            wallet_address: None,
            keystore: None,
            wallet_password_file: None,
            rpc_url: None,
        }),
    )
    .await
    .expect_err("bad uuid");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn old_task_retry_fee_redirects_without_http() {
    let server = MockServer::start().await;
    let err = task::run(
        &ctx_for(&server),
        task::Command::RetryFee(IdOnlyArgs { id: TASK_ID.into() }),
    )
    .await
    .expect_err("redirect");
    match err {
        CmdError::Usage(m) => {
            assert!(
                m.contains(&format!("`taskfast fee retry {TASK_ID}`")),
                "{m}"
            );
        }
        other => panic!("expected Usage, got {other:?}"),
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn old_task_retry_fee_dry_run_prints_the_same_redirect() {
    let server = MockServer::start().await;
    let mut ctx = ctx_for(&server);
    ctx.dry_run = true;
    let err = task::run(
        &ctx,
        task::Command::RetryFee(IdOnlyArgs { id: TASK_ID.into() }),
    )
    .await
    .expect_err("redirect even in dry-run");
    assert!(
        matches!(&err, CmdError::Usage(m) if m.contains("taskfast fee retry")),
        "got {err:?}"
    );
}

use std::path::{Path, PathBuf};
use std::time::Duration;

type Plant = Box<dyn Fn(&Path)>;

const OTHER_TASK: &str = "00000000-0000-0000-0000-0000000000bb";

fn hash_of(byte: u8) -> String {
    format!("0x{}", format!("{byte:02x}").repeat(32))
}

fn tx_mined(hash: &str) -> Value {
    json!({ "hash": hash, "blockNumber": "0x1a2b3", "blockHash": hash_of(0x77) })
}

fn receipt_of(hash: &str, status: &str) -> Value {
    json!({ "transactionHash": hash, "status": status })
}

fn node_holds(node: &MockTempoRpc, hash: &str) {
    node.set_raw("eth_getTransactionByHash", tx_mined(hash));
    node.set_raw("eth_getTransactionReceipt", receipt_of(hash, "0x1"));
}

fn write_private(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn journal_in(dir: &Path) -> serde_json::Map<String, Value> {
    match std::fs::read_to_string(dir.join("fee_retries.json")) {
        Ok(raw) => serde_json::from_str(&raw).unwrap(),
        Err(_) => serde_json::Map::new(),
    }
}

fn lock_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| Path::new(n).extension().is_some_and(|e| e == "lock"))
        .collect()
}

struct Rig {
    api: MockServer,
    node: Arc<MockTempoRpc>,
    rpc_url: String,
    wallet: TestWallet,
    state: tempfile::TempDir,
}

impl Rig {
    async fn bare() -> Self {
        let (rpc_url, node) = testnet_node();
        Rig {
            api: MockServer::start().await,
            node,
            rpc_url,
            wallet: create_test_wallet(),
            state: common::private_tempdir(),
        }
    }

    async fn new() -> Self {
        let rig = Self::bare().await;
        mock_payment_data(&rig.api, TOKEN_ADDR).await;
        rig
    }

    fn ctx(&self) -> Ctx {
        let mut ctx = ctx_for(&self.api);
        ctx.allow_custom_endpoints = true;
        ctx.config_path = self.state.path().join("config.json");
        ctx
    }

    fn cmd(&self) -> Command {
        retry_wallet(
            &self.wallet.keystore_path,
            &self.wallet.password_path,
            &self.wallet.address,
            Some(self.rpc_url.clone()),
        )
    }

    async fn post_ok(&self) {
        Mock::given(method("POST"))
            .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "task_id": TASK_ID,
                "status": "pending_evaluation",
                "message": "Submission fee charge re-attempted",
            })))
            .mount(&self.api)
            .await;
    }

    async fn post_error(&self, status: u16, code: &str, message: &str) {
        Mock::given(method("POST"))
            .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "error": code,
                "message": message,
            })))
            .mount(&self.api)
            .await;
    }

    async fn requests(&self, http_method: &str) -> usize {
        self.api
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == http_method && r.url.path().ends_with("/retry-fee"))
            .count()
    }

    fn broadcasts(&self) -> usize {
        self.node.sent_transactions().len()
    }

    fn journal(&self) -> serde_json::Map<String, Value> {
        journal_in(self.state.path())
    }
}

struct DirOnGet(PathBuf);

impl wiremock::Respond for DirOnGet {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        std::fs::create_dir(&self.0).unwrap();
        ResponseTemplate::new(200).set_body_json(payment_json(TOKEN_ADDR))
    }
}

struct GatedGet {
    arrived: Arc<tokio::sync::Notify>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl wiremock::Respond for GatedGet {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        self.arrived.notify_one();
        let _ = self
            .release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10));
        ResponseTemplate::new(200).set_body_json(payment_json(TOKEN_ADDR))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_retries_same_task_one_broadcast() {
    let rig = Rig::bare().await;
    let arrived = Arc::new(tokio::sync::Notify::new());
    let (release, gate) = std::sync::mpsc::channel();
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(GatedGet {
            arrived: arrived.clone(),
            release: std::sync::Mutex::new(gate),
        })
        .mount(&rig.api)
        .await;
    rig.post_ok().await;

    let first = {
        let (ctx, cmd) = (rig.ctx(), rig.cmd());
        tokio::spawn(async move { run(&ctx, cmd).await })
    };
    tokio::time::timeout(Duration::from_secs(10), arrived.notified())
        .await
        .expect("the first retry never reached the payment request");

    let second = tokio::time::timeout(Duration::from_secs(10), run(&rig.ctx(), rig.cmd()))
        .await
        .expect("the overlapping retry must return, not wait");
    release.send(()).unwrap();
    let first = first.await.unwrap();

    first.expect("the first retry owns the task");
    match second.expect_err("the overlapping retry must be refused") {
        CmdError::Validation { code, .. } => assert_eq!(code, "retry_in_progress"),
        other => panic!("expected retry_in_progress, got {other:?}"),
    }
    assert_eq!(rig.broadcasts(), 1, "exactly one payment");
    assert_eq!(rig.requests("GET").await, 1, "the loser never fetched");
    assert_eq!(rig.journal().len(), 0, "the submitted voucher was cleared");
}

#[test]
fn concurrent_record_and_clear_lose_no_entries() {
    use taskfast_cli::state_store::StateStore;

    for round in 0..15 {
        let dir = common::private_tempdir();
        let store = StateStore::from_config_path(&dir.path().join("config.json"));
        let tasks: Vec<uuid::Uuid> = (0..16).map(|_| uuid::Uuid::new_v4()).collect();
        let barrier = Arc::new(std::sync::Barrier::new(tasks.len()));
        let threads: Vec<_> = tasks
            .iter()
            .enumerate()
            .map(|(i, task)| {
                let (store, barrier, task) = (store.clone(), barrier.clone(), *task);
                std::thread::spawn(move || {
                    barrier.wait();
                    store
                        .record_pending_fee_retry(&task, &hash_of(i as u8 + 1))
                        .unwrap();
                    if i % 2 == 0 {
                        store.clear_pending_fee_retry(&task).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        for (i, task) in tasks.iter().enumerate() {
            let expected = (i % 2 == 1).then(|| hash_of(i as u8 + 1));
            assert_eq!(
                store.get_pending_fee_retry(task),
                expected,
                "round {round} task {i}"
            );
        }
    }
}

#[tokio::test]
async fn retry_not_needed_after_broadcast_keeps_voucher_and_says_do_not_pay() {
    let rig = Rig::new().await;
    rig.post_error(409, "retry_not_needed", "still confirming")
        .await;

    let err = run(&rig.ctx(), rig.cmd()).await.expect_err("409");
    let (source, recovery) = partial_parts(err);
    assert!(matches!(source, CmdError::Validation { ref code, .. } if code == "retry_not_needed"));

    let saved = rig.journal();
    let hash = saved
        .get(TASK_ID)
        .and_then(Value::as_str)
        .expect("the broadcast hash stays saved")
        .to_string();
    assert_eq!(recovery.signed_tx_hash, hash);
    assert!(
        recovery.text.contains("Do not pay again"),
        "{}",
        recovery.text
    );
    assert!(recovery.text.contains(&hash), "{}", recovery.text);
    assert!(
        !recovery.text.contains("--submission-fee-voucher"),
        "{}",
        recovery.text
    );
}

#[tokio::test]
async fn dry_run_with_saved_voucher_posts_nothing_and_creates_no_lock() {
    let rig = Rig::new().await;
    let saved = hash_of(0x77);
    let body = json!({ TASK_ID: saved }).to_string();
    write_private(&rig.state.path().join("fee_retries.json"), &body);

    let mut ctx = rig.ctx();
    ctx.dry_run = true;
    let env = run(&ctx, rig.cmd()).await.expect("dry run previews");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["submission_fee_voucher"], saved);

    assert_eq!(rig.requests("POST").await, 0);
    assert_eq!(rig.broadcasts(), 0);
    assert_eq!(lock_files(rig.state.path()), Vec::<String>::new());
    assert_eq!(
        std::fs::read_to_string(rig.state.path().join("fee_retries.json")).unwrap(),
        body
    );
}

#[tokio::test]
async fn dry_run_in_an_empty_state_dir_creates_nothing() {
    let rig = Rig::new().await;
    let mut ctx = rig.ctx();
    ctx.dry_run = true;
    run(&ctx, rig.cmd()).await.expect("dry run previews");
    let entries: Vec<_> = std::fs::read_dir(rig.state.path()).unwrap().collect();
    assert_eq!(entries.len(), 0);
}

#[tokio::test]
async fn invalid_journal_blocks_the_broadcast_and_is_left_untouched() {
    let cases: Vec<(&str, Plant)> = vec![
        (
            "malformed",
            Box::new(|d| write_private(&d.join("fee_retries.json"), "{ not json")),
        ),
        (
            "not a string map",
            Box::new(|d| write_private(&d.join("fee_retries.json"), "[1,2]")),
        ),
        (
            "a directory",
            Box::new(|d| std::fs::create_dir(d.join("fee_retries.json")).unwrap()),
        ),
        (
            "non-utf8",
            Box::new(|d| {
                use std::os::unix::fs::PermissionsExt;
                let p = d.join("fee_retries.json");
                std::fs::write(&p, [0xff, 0xfe, 0x00]).unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            }),
        ),
        (
            "a bad saved voucher",
            Box::new(|d| {
                write_private(
                    &d.join("fee_retries.json"),
                    &json!({ TASK_ID: "not-hex" }).to_string(),
                )
            }),
        ),
        (
            "unreadable",
            Box::new(|d| {
                use std::os::unix::fs::PermissionsExt;
                let p = d.join("fee_retries.json");
                write_private(&p, "{}");
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            }),
        ),
        (
            "a symlink",
            Box::new(|d| {
                std::os::unix::fs::symlink("/dev/null", d.join("fee_retries.json")).unwrap()
            }),
        ),
        (
            "an unwritable state directory",
            Box::new(|d| {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o500)).unwrap();
            }),
        ),
    ];
    for (name, plant) in cases {
        let rig = Rig::new().await;
        rig.post_ok().await;
        plant(rig.state.path());
        let before = std::fs::read(rig.state.path().join("fee_retries.json")).ok();

        let err = run(&rig.ctx(), rig.cmd()).await.expect_err(name);
        assert!(matches!(err, CmdError::Usage(_)), "{name}: {err:?}");
        assert_eq!(rig.broadcasts(), 0, "{name}");
        assert_eq!(rig.requests("GET").await, 0, "{name}");
        assert_eq!(rig.requests("POST").await, 0, "{name}");
        assert_eq!(
            std::fs::read(rig.state.path().join("fee_retries.json")).ok(),
            before,
            "{name}"
        );
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(rig.state.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
    }
}

#[tokio::test]
async fn a_fifo_journal_blocks_the_broadcast_without_hanging() {
    let rig = Rig::new().await;
    rig.post_ok().await;
    let fifo = rig.state.path().join("fee_retries.json");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let unblock = fifo.clone();
    std::thread::spawn(move || {
        use std::io::Write;
        std::thread::sleep(Duration::from_millis(800));
        for _ in 0..10 {
            if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(&unblock) {
                let _ = f.write_all(b"{}");
            }
        }
    });

    let started = std::time::Instant::now();
    let err = run(&rig.ctx(), rig.cmd()).await.expect_err("fifo");
    assert!(started.elapsed() < Duration::from_millis(700), "blocked");
    assert!(matches!(err, CmdError::Usage(_)), "{err:?}");
    assert_eq!(rig.broadcasts(), 0);
}

#[tokio::test]
async fn a_symlinked_state_dir_is_refused_with_and_without_a_saved_voucher() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    for saved in [false, true] {
        let rig = Rig::new().await;
        rig.post_ok().await;
        let root = common::private_tempdir();
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
        if saved {
            write_private(
                &elsewhere.join("fee_retries.json"),
                &json!({ TASK_ID: hash_of(0x55) }).to_string(),
            );
        }
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&elsewhere, work.join(".taskfast")).unwrap();
        let mut ctx = rig.ctx();
        ctx.config_path = work.join(".taskfast").join("config.json");

        let err = run(&ctx, rig.cmd()).await.expect_err("symlinked state dir");
        match &err {
            CmdError::Usage(message) => {
                assert!(message.contains("symlink"), "saved={saved}: {message}")
            }
            other => panic!("saved={saved}: {other:?}"),
        }
        assert_eq!(rig.broadcasts(), 0, "saved={saved}");
        assert_eq!(rig.requests("GET").await, 0, "saved={saved}");
        assert_eq!(rig.requests("POST").await, 0, "saved={saved}");
    }
}

#[tokio::test]
async fn an_unusable_lock_file_blocks_the_broadcast() {
    use std::os::unix::fs::symlink;
    let cases: Vec<(&str, Plant)> = vec![
        (
            "ledger lock is a directory",
            Box::new(|d| std::fs::create_dir(d.join("fee_retries.lock")).unwrap()),
        ),
        (
            "task lock is a directory",
            Box::new(|d| std::fs::create_dir(d.join("fee_retries.run.lock")).unwrap()),
        ),
        (
            "task lock is a symlink",
            Box::new(|d| symlink("/dev/null", d.join("fee_retries.run.lock")).unwrap()),
        ),
        (
            "ledger lock is a symlink",
            Box::new(|d| symlink("/dev/null", d.join("fee_retries.lock")).unwrap()),
        ),
    ];
    for (name, plant) in cases {
        let rig = Rig::new().await;
        rig.post_ok().await;
        plant(rig.state.path());
        let err = run(&rig.ctx(), rig.cmd()).await.expect_err(name);
        assert!(matches!(err, CmdError::Usage(_)), "{name}: {err:?}");
        assert_eq!(rig.broadcasts(), 0, "{name}");
        assert_eq!(rig.requests("GET").await, 0, "{name}");
    }
}

#[tokio::test]
async fn a_failed_signed_write_sends_nothing() {
    let rig = Rig::bare().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .respond_with(DirOnGet(rig.state.path().join("fee_retries.json")))
        .mount(&rig.api)
        .await;
    rig.post_ok().await;

    let err = run(&rig.ctx(), rig.cmd()).await.expect_err("write fails");
    match err {
        CmdError::Usage(message) => {
            assert!(message.contains("nothing was sent"), "{message}");
        }
        other => panic!("expected Usage, got {other:?}"),
    }
    assert_eq!(rig.broadcasts(), 0);
    assert_eq!(rig.requests("POST").await, 0);
}

#[tokio::test]
async fn a_failed_submit_is_a_partial_with_only_local_text() {
    let rig = Rig::new().await;
    rig.post_error(500, "internal_server_error", "secret-server-text")
        .await;

    let err = run(&rig.ctx(), rig.cmd()).await.expect_err("500");
    let exit = err.exit_code();
    let (source, recovery) = partial_parts(err);
    assert_eq!(source.exit_code(), exit);
    assert_eq!(recovery.operation, "fee_transfer");
    assert_eq!(recovery.state, "voucher_submit_failed");
    let notice = recovery.notice();
    assert!(!notice.contains("secret-server-text"), "{notice}");
    assert!(notice.contains(&recovery.signed_tx_hash), "{notice}");
    assert!(notice.contains("saved"), "{notice}");
}

#[tokio::test]
async fn an_ephemeral_config_refuses_a_new_payment_before_any_request() {
    for config in ["/dev/null", "/dev/stdin"] {
        let rig = Rig::new().await;
        rig.post_ok().await;
        let mut ctx = rig.ctx();
        ctx.config_path = PathBuf::from(config);
        let err = run(&ctx, rig.cmd()).await.expect_err(config);
        assert!(matches!(err, CmdError::Usage(_)), "{config}: {err:?}");
        assert_eq!(rig.requests("GET").await, 0, "{config}");
        assert_eq!(rig.broadcasts(), 0, "{config}");
    }
}

#[tokio::test]
async fn hash_reused_clears_only_the_matching_saved_hash() {
    let rig = Rig::new().await;
    write_private(
        &rig.state.path().join("fee_retries.json"),
        &json!({ OTHER_TASK: hash_of(0x22) }).to_string(),
    );
    rig.post_error(409, "submission_fee_hash_reused", "held elsewhere")
        .await;

    let err = run(&rig.ctx(), rig.cmd()).await.expect_err("409");
    let (_, recovery) = partial_parts(err);
    assert!(recovery.text.contains("fresh payment parameters"));

    let saved = rig.journal();
    assert_eq!(saved.get(TASK_ID), None, "the refused hash is cleared");
    assert_eq!(
        saved.get(OTHER_TASK).and_then(Value::as_str),
        Some(hash_of(0x22).as_str()),
        "another task's entry survives"
    );
}

#[tokio::test]
async fn explicit_success_keeps_a_different_saved_hash() {
    let rig = Rig::new().await;
    let saved = json!({ TASK_ID: hash_of(0xbb) }).to_string();
    write_private(&rig.state.path().join("fee_retries.json"), &saved);
    rig.post_ok().await;

    run(&rig.ctx(), retry_with_voucher(&hash_of(0xaa)))
        .await
        .expect("explicit retry");
    assert_eq!(
        rig.journal().get(TASK_ID).and_then(Value::as_str),
        Some(hash_of(0xbb).as_str())
    );
}

#[tokio::test]
async fn explicit_success_clears_the_same_voucher_whatever_its_case() {
    let rig = Rig::new().await;
    write_private(
        &rig.state.path().join("fee_retries.json"),
        &json!({ TASK_ID: "0xabcdef01", OTHER_TASK: hash_of(0x22) }).to_string(),
    );
    rig.post_ok().await;

    run(&rig.ctx(), retry_with_voucher("0xABCDEF01"))
        .await
        .expect("explicit retry");
    let saved = rig.journal();
    assert_eq!(saved.get(TASK_ID), None);
    assert!(saved.contains_key(OTHER_TASK));
}

#[tokio::test]
async fn explicit_hash_reused_clears_the_matching_saved_hash() {
    let rig = Rig::new().await;
    write_private(
        &rig.state.path().join("fee_retries.json"),
        &json!({ TASK_ID: hash_of(0xaa), OTHER_TASK: hash_of(0x22) }).to_string(),
    );
    rig.post_error(409, "submission_fee_hash_reused", "held elsewhere")
        .await;

    let err = run(&rig.ctx(), retry_with_voucher(&hash_of(0xaa)))
        .await
        .expect_err("409");
    assert!(
        matches!(err, CmdError::Validation { ref code, .. } if code == "submission_fee_hash_reused")
    );
    let saved = rig.journal();
    assert_eq!(saved.get(TASK_ID), None);
    assert!(saved.contains_key(OTHER_TASK));
}

#[tokio::test]
async fn an_unconfirmed_broadcast_hash_is_saved_and_reused() {
    let rig = Rig::new().await;
    rig.node.lose_broadcast_ack();

    let err = run(&rig.ctx(), rig.cmd()).await.expect_err("lost ack");
    let (_, recovery) = partial_parts(err);
    assert_eq!(recovery.state, "broadcast_unconfirmed");
    let hash = recovery.signed_tx_hash.clone();
    node_holds(&rig.node, &hash);
    let notice = recovery.notice();
    assert!(
        notice.contains("again. The hash is saved in this state"),
        "{notice}"
    );
    assert!(!notice.contains("--submission-fee-voucher"), "{notice}");
    assert_eq!(
        rig.journal().get(TASK_ID).and_then(Value::as_str),
        Some(hash.as_str())
    );
    assert_eq!(rig.requests("POST").await, 0);

    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .and(body_json(json!({ "submission_fee_voucher": hash })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "status": "pending_evaluation",
            "message": "ok",
        })))
        .mount(&rig.api)
        .await;
    run(&rig.ctx(), rig.cmd())
        .await
        .expect("the saved hash is submitted");
    assert_eq!(rig.broadcasts(), 1, "no second payment");
    assert_eq!(rig.journal().get(TASK_ID), None);
}

#[tokio::test]
async fn a_journal_written_by_the_previous_release_is_reused() {
    let rig = Rig::new().await;
    let saved = hash_of(0x31);
    node_holds(&rig.node, &saved);
    std::fs::write(
        rig.state.path().join("fee_retries.json"),
        format!("{{\n  \"{TASK_ID}\": \"{saved}\"\n}}"),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            rig.state.path().join("fee_retries.json"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .and(body_json(json!({ "submission_fee_voucher": saved })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "status": "pending_evaluation",
            "message": "ok",
        })))
        .expect(1)
        .mount(&rig.api)
        .await;

    run(&rig.ctx(), rig.cmd()).await.expect("reuse");
    assert_eq!(rig.broadcasts(), 0);
}

fn discard_cmd(checked: &str) -> Command {
    Command::Retry(RetryArgs {
        task_id: TASK_ID.into(),
        submission_fee_voucher: None,
        discard_saved_voucher: Some(checked.into()),
        wallet_address: None,
        keystore: None,
        wallet_password_file: None,
        rpc_url: None,
    })
}

#[tokio::test]
async fn discard_saved_voucher_forgets_only_this_task_and_sends_nothing() {
    let rig = Rig::new().await;
    write_private(
        &rig.state.path().join("fee_retries.json"),
        &json!({ TASK_ID: hash_of(0xaa), OTHER_TASK: hash_of(0x22) }).to_string(),
    );

    let mut dry = rig.ctx();
    dry.dry_run = true;
    let env = run(&dry, discard_cmd(&hash_of(0xaa)))
        .await
        .expect("dry run");
    assert_eq!(
        envelope_value(&env)["data"]["submission_fee_voucher"],
        hash_of(0xaa)
    );
    assert_eq!(rig.journal().len(), 2, "a dry run changes nothing");

    let upper = hash_of(0xaa).replace("aa", "AA");
    let env = run(&rig.ctx(), discard_cmd(&upper)).await.expect("discard");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["action"], "discarded_saved_voucher");
    assert_eq!(v["data"]["submission_fee_voucher"], hash_of(0xaa));
    let saved = rig.journal();
    assert_eq!(saved.get(TASK_ID), None);
    assert!(saved.contains_key(OTHER_TASK));

    let env = run(&rig.ctx(), discard_cmd(&hash_of(0xaa)))
        .await
        .expect("discard again");
    assert!(envelope_value(&env)["data"]["submission_fee_voucher"].is_null());
    assert_eq!(rig.requests("GET").await + rig.requests("POST").await, 0);
    assert_eq!(rig.broadcasts(), 0);
}

#[tokio::test]
async fn discard_refuses_a_saved_hash_that_changed_since_it_was_checked() {
    let rig = Rig::new().await;
    write_private(
        &rig.state.path().join("fee_retries.json"),
        &json!({ TASK_ID: hash_of(0xbb) }).to_string(),
    );

    for dry_run in [true, false] {
        let mut ctx = rig.ctx();
        ctx.dry_run = dry_run;
        match run(&ctx, discard_cmd(&hash_of(0xaa))).await {
            Err(CmdError::Validation { code, message }) => {
                assert_eq!(code, "saved_voucher_changed");
                assert!(message.contains(&hash_of(0xbb)), "{message}");
            }
            other => panic!("dry_run={dry_run}: {other:?}"),
        }
        assert_eq!(
            rig.journal().get(TASK_ID).and_then(Value::as_str),
            Some(hash_of(0xbb).as_str()),
            "dry_run={dry_run}"
        );
    }
}

#[test]
fn discard_needs_the_checked_hash_and_conflicts_with_an_explicit_voucher() {
    use clap::Parser;
    assert!(RetryArgs::try_parse_from(["retry", TASK_ID, "--discard-saved-voucher"]).is_err());
    assert!(RetryArgs::try_parse_from([
        "retry",
        TASK_ID,
        "--discard-saved-voucher",
        "0xaa",
        "--submission-fee-voucher",
        "0xaa",
    ])
    .is_err());
    assert!(
        RetryArgs::try_parse_from(["retry", TASK_ID, "--discard-saved-voucher", "0xaa"]).is_ok()
    );
}

struct Hook {
    act: Box<dyn Fn() + Send + Sync>,
    template: ResponseTemplate,
}

impl wiremock::Respond for Hook {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        (self.act)();
        self.template.clone()
    }
}

type MoveState = Box<dyn Fn(&Path) -> (PathBuf, Box<dyn Fn() + Send + Sync>)>;

async fn assert_not_saved_when_the_state_path_moves(move_state: MoveState) {
    for on_get in [true, false] {
        let rig = Rig::bare().await;
        let work = common::private_tempdir();
        let (config, act) = move_state(work.path());
        let act = Arc::new(act);
        let hook = |template| {
            let act = act.clone();
            Hook {
                act: Box::new(move || act()),
                template,
            }
        };
        let ok = ResponseTemplate::new(200).set_body_json(payment_json(TOKEN_ADDR));
        let failed = ResponseTemplate::new(500).set_body_json(json!({
            "error": "internal_server_error",
            "message": "database exploded",
        }));
        let get = Mock::given(method("GET")).and(path(format!("/tasks/{TASK_ID}/retry-fee")));
        let post = Mock::given(method("POST")).and(path(format!("/tasks/{TASK_ID}/retry-fee")));
        if on_get {
            get.respond_with(hook(ok)).mount(&rig.api).await;
            post.respond_with(failed).mount(&rig.api).await;
        } else {
            get.respond_with(ok).mount(&rig.api).await;
            post.respond_with(hook(failed)).mount(&rig.api).await;
        }
        let mut ctx = rig.ctx();
        ctx.config_path = config;

        let err = run(&ctx, rig.cmd()).await.expect_err("500");
        let case = format!("on_get={on_get}");
        if on_get {
            match err {
                CmdError::Usage(message) => {
                    assert!(message.contains("nothing was sent"), "{case}: {message}");
                }
                other => panic!("{case}: expected Usage, got {other:?}"),
            }
            assert_eq!(rig.broadcasts(), 0, "{case}");
            continue;
        }
        let (_, recovery) = partial_parts(err);
        let hash = recovery.signed_tx_hash.clone();
        assert!(
            recovery.text.contains("NOT saved"),
            "{case}: {}",
            recovery.text
        );
        assert!(
            !recovery.text.contains("is saved"),
            "{case}: {}",
            recovery.text
        );
        assert!(
            recovery
                .text
                .contains(&format!("--submission-fee-voucher {hash}")),
            "{case}: {}",
            recovery.text
        );
    }
}

#[tokio::test]
async fn a_state_dir_renamed_during_the_retry_is_not_reported_as_saved() {
    assert_not_saved_when_the_state_path_moves(Box::new(|work| {
        let (active, moved) = (work.join(".taskfast"), work.join(".taskfast-backup"));
        let config = active.join("config.json");
        let act: Box<dyn Fn() + Send + Sync> =
            Box::new(move || std::fs::rename(&active, &moved).unwrap());
        (config, act)
    }))
    .await;
}

#[tokio::test]
async fn a_symlink_switched_during_the_retry_is_not_reported_as_saved() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    assert_not_saved_when_the_state_path_moves(Box::new(|work| {
        let (a, b, current) = (work.join("a"), work.join("b"), work.join("current"));
        for dir in [&a, &b] {
            std::fs::create_dir(dir).unwrap();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        symlink(&a, &current).unwrap();
        let config = current.join(".taskfast").join("config.json");
        let act: Box<dyn Fn() + Send + Sync> = Box::new(move || {
            std::fs::remove_file(&current).unwrap();
            symlink(&b, &current).unwrap();
        });
        (config, act)
    }))
    .await;
}

#[tokio::test]
async fn explicit_signed_bytes_clear_the_saved_hash_they_hash_to_and_only_that() {
    let raw = format!("0x02f8{}", "ab".repeat(100));
    let hashed = format!(
        "{:#x}",
        alloy_primitives::keccak256(alloy_primitives::hex::decode(&raw).unwrap())
    );

    let rig = Rig::new().await;
    write_private(
        &rig.state.path().join("fee_retries.json"),
        &json!({ TASK_ID: hashed, OTHER_TASK: hash_of(0x22) }).to_string(),
    );
    rig.post_ok().await;
    run(&rig.ctx(), retry_with_voucher(&raw))
        .await
        .expect("explicit retry");
    let saved = rig.journal();
    assert_eq!(saved.get(TASK_ID), None, "the matching hash is cleared");
    assert!(saved.contains_key(OTHER_TASK));

    let rig = Rig::new().await;
    write_private(
        &rig.state.path().join("fee_retries.json"),
        &json!({ TASK_ID: hash_of(0x99) }).to_string(),
    );
    rig.post_ok().await;
    run(&rig.ctx(), retry_with_voucher(&raw))
        .await
        .expect("explicit retry");
    assert_eq!(
        rig.journal().get(TASK_ID).and_then(Value::as_str),
        Some(hash_of(0x99).as_str()),
        "a different hash survives"
    );
}

#[tokio::test]
async fn a_hash_removed_or_replaced_while_the_request_is_in_flight_is_not_reported_as_saved() {
    use taskfast_cli::state_store::StateStore;
    for replacement in [None, Some(hash_of(0x99))] {
        let rig = Rig::bare().await;
        mock_payment_data(&rig.api, TOKEN_ADDR).await;
        let task = uuid::Uuid::parse_str(TASK_ID).unwrap();
        let store = StateStore::from_config_path(&rig.state.path().join("config.json"));
        let hook = Hook {
            act: Box::new({
                let replacement = replacement.clone();
                move || {
                    store.clear_pending_fee_retry(&task).unwrap();
                    if let Some(other) = &replacement {
                        store.record_pending_fee_retry(&task, other).unwrap();
                    }
                }
            }),
            template: ResponseTemplate::new(500).set_body_json(json!({
                "error": "internal_server_error",
                "message": "database exploded",
            })),
        };
        Mock::given(method("POST"))
            .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
            .respond_with(hook)
            .mount(&rig.api)
            .await;

        let err = run(&rig.ctx(), rig.cmd()).await.expect_err("500");
        let (_, recovery) = partial_parts(err);
        let hash = recovery.signed_tx_hash.clone();
        let case = format!("replacement={replacement:?}");
        assert!(
            recovery.text.contains("NOT saved"),
            "{case}: {}",
            recovery.text
        );
        assert!(
            !recovery.text.contains("is saved"),
            "{case}: {}",
            recovery.text
        );
        assert!(
            recovery
                .text
                .contains(&format!("--submission-fee-voucher {hash}")),
            "{case}: {}",
            recovery.text
        );
    }
}

#[tokio::test]
async fn an_explicit_raw_transfer_voucher_is_posted_unchanged() {
    let server = MockServer::start().await;
    let raw = format!("0x02f8{}", "AB".repeat(120));
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .and(body_json(json!({ "submission_fee_voucher": raw })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "status": "pending_evaluation",
            "message": "ok",
        })))
        .expect(1)
        .mount(&server)
        .await;
    run(&ctx_for(&server), retry_with_voucher(&raw))
        .await
        .expect("raw voucher");
}

#[test]
fn the_published_fee_journal_api_is_unchanged() {
    use taskfast_cli::state_store::StateStore;
    let store = StateStore::ephemeral();
    let task = uuid::Uuid::new_v4();
    let _: Option<String> = store.get_pending_fee_retry(&task);
    let _: std::io::Result<()> = store.record_pending_fee_retry(&task, "0xaa");
    let _: std::io::Result<()> = store.clear_pending_fee_retry(&task);
}

fn hold_run_lock(dir: &Path) -> std::fs::File {
    use fs4::FileExt;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("fee_retries.run.lock"))
        .unwrap();
    FileExt::lock(&file).unwrap();
    file
}

fn assert_in_progress(err: CmdError, what: &str) {
    match err {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "retry_in_progress", "{what}");
            assert!(message.contains("state directory"), "{what}: {message}");
        }
        other => panic!("{what}: expected retry_in_progress, got {other:?}"),
    }
}

#[tokio::test]
async fn an_explicit_voucher_is_refused_while_a_retry_runs() {
    let rig = Rig::new().await;
    rig.post_ok().await;
    let _held = hold_run_lock(rig.state.path());

    let err = run(&rig.ctx(), retry_with_voucher(VOUCHER))
        .await
        .expect_err("a retry holds the state directory");
    assert_in_progress(err, "explicit voucher");
    assert_eq!(rig.requests("POST").await, 0);
}

#[tokio::test]
async fn a_discard_is_refused_while_a_retry_runs() {
    let rig = Rig::new().await;
    let saved = hash_of(0xaa);
    let body = json!({ TASK_ID: saved }).to_string();
    write_private(&rig.state.path().join("fee_retries.json"), &body);
    let _held = hold_run_lock(rig.state.path());

    let err = run(&rig.ctx(), discard_cmd(&saved))
        .await
        .expect_err("a retry holds the state directory");
    assert_in_progress(err, "discard");
    assert_eq!(
        std::fs::read_to_string(rig.state.path().join("fee_retries.json")).unwrap(),
        body
    );
}

#[tokio::test]
async fn a_retry_is_refused_while_a_retry_for_another_task_runs() {
    let rig = Rig::new().await;
    rig.post_ok().await;
    let _held = hold_run_lock(rig.state.path());

    let err = run(&rig.ctx(), rig.cmd())
        .await
        .expect_err("another retry holds the state directory");
    assert_in_progress(err, "auto send");
    assert_eq!(rig.requests("GET").await, 0);
    assert_eq!(rig.broadcasts(), 0);
}

#[tokio::test]
async fn a_dry_run_previews_while_a_retry_runs() {
    let rig = Rig::new().await;
    let saved = hash_of(0xaa);
    let body = json!({ TASK_ID: saved }).to_string();
    write_private(&rig.state.path().join("fee_retries.json"), &body);
    let _held = hold_run_lock(rig.state.path());

    let mut ctx = rig.ctx();
    ctx.dry_run = true;
    let env = run(&ctx, rig.cmd()).await.expect("a dry run takes no lock");
    assert_eq!(
        envelope_value(&env)["data"]["submission_fee_voucher"],
        saved
    );
    assert_eq!(rig.requests("POST").await, 0);
    assert_eq!(
        std::fs::read_to_string(rig.state.path().join("fee_retries.json")).unwrap(),
        body
    );
}

fn other_task_cmd(rig: &Rig) -> Command {
    match rig.cmd() {
        Command::Retry(mut args) => {
            args.task_id = OTHER_TASK.into();
            Command::Retry(args)
        }
    }
}

fn joined_on_one_thread(second_task_is_other: bool) {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = runtime.block_on(async {
            let rig = Rig::new().await;
            rig.post_ok().await;
            for (verb, body) in [
                ("GET", payment_json(TOKEN_ADDR)),
                (
                    "POST",
                    json!({ "task_id": OTHER_TASK, "status": "pending_evaluation", "message": "ok" }),
                ),
            ] {
                Mock::given(method(verb))
                    .and(path(format!("/tasks/{OTHER_TASK}/retry-fee")))
                    .respond_with(ResponseTemplate::new(200).set_body_json(body))
                    .mount(&rig.api)
                    .await;
            }
            rig.node.set_broadcast_delay(Duration::from_millis(300));
            let second = if second_task_is_other {
                other_task_cmd(&rig)
            } else {
                rig.cmd()
            };
            let (first_ctx, second_ctx) = (rig.ctx(), rig.ctx());
            let (a, b) = tokio::join!(run(&first_ctx, rig.cmd()), run(&second_ctx, second));
            (a.is_ok(), b, rig.broadcasts())
        });
        let _ = done.send(outcome);
    });
    let (first_ok, second, broadcasts) = finished
        .recv_timeout(Duration::from_secs(20))
        .expect("two retries joined on one thread must not hang");
    assert!(first_ok);
    assert_in_progress(second.expect_err("the loser is refused"), "join");
    assert_eq!(broadcasts, 1);
}

#[test]
fn a_single_thread_join_of_two_retries_for_one_task_sends_once() {
    joined_on_one_thread(false);
}

#[test]
fn a_single_thread_join_of_two_tasks_sends_once_and_does_not_hang() {
    joined_on_one_thread(true);
}

const SECRET: &str = "secret-rpc-text";

type Reply = Box<dyn Fn(&str) -> Value>;

async fn assert_saved_hash_stops(name: &str, script: impl FnOnce(&MockTempoRpc, &str)) {
    let rig = Rig::new().await;
    rig.post_ok().await;
    let saved = hash_of(0x44);
    let body = json!({ TASK_ID: saved }).to_string();
    write_private(&rig.state.path().join("fee_retries.json"), &body);
    script(&rig.node, &saved);

    let err = run(&rig.ctx(), rig.cmd()).await.expect_err(name);
    let (_, recovery) = partial_parts(err);
    assert_eq!(recovery.state, "broadcast_unconfirmed", "{name}");
    assert_eq!(recovery.signed_tx_hash, saved, "{name}");
    let notice = recovery.notice();
    assert!(notice.contains("Do not pay again"), "{name}: {notice}");
    for leaked in [SECRET, rig.rpc_url.as_str(), "--submission-fee-voucher"] {
        assert!(!notice.contains(leaked), "{name}: {notice}");
    }
    if notice.contains("--discard-saved-voucher") {
        assert!(notice.contains("independent evidence"), "{name}: {notice}");
    }
    assert_eq!(rig.requests("POST").await, 0, "{name}");
    assert_eq!(rig.requests("GET").await, 0, "{name}");
    assert_eq!(rig.broadcasts(), 0, "{name}");
    assert_eq!(
        std::fs::read_to_string(rig.state.path().join("fee_retries.json")).unwrap(),
        body,
        "{name}"
    );
}

#[tokio::test]
async fn a_saved_hash_the_node_never_saw_is_not_submitted() {
    assert_saved_hash_stops("null lookup", |node, _| {
        node.set_raw("eth_getTransactionByHash", Value::Null);
    })
    .await;
}

#[tokio::test]
async fn a_saved_hash_with_a_mismatched_lookup_is_not_submitted() {
    assert_saved_hash_stops("another hash", |node, _| {
        let other = json!({ "hash": hash_of(0x55), "blockNumber": null, "blockHash": null, "note": SECRET });
        node.set_raw("eth_getTransactionByHash", other);
    })
    .await;
}

#[tokio::test]
async fn a_saved_hash_with_an_unusable_lookup_is_not_submitted() {
    let cases: Vec<(&str, Reply)> = vec![
        ("a string", Box::new(|_| json!(SECRET))),
        ("no block fields", Box::new(|h| json!({ "hash": h }))),
        (
            "no block hash",
            Box::new(|h| json!({ "hash": h, "blockNumber": null })),
        ),
        (
            "number only pending",
            Box::new(|h| json!({ "hash": h, "blockNumber": "0x1", "blockHash": null })),
        ),
        (
            "a numeric block number",
            Box::new(|h| json!({ "hash": h, "blockNumber": 7, "blockHash": hash_of(0x77) })),
        ),
        (
            "a short block hash",
            Box::new(|h| json!({ "hash": h, "blockNumber": "0x1", "blockHash": "0xabcd" })),
        ),
    ];
    for (name, reply) in cases {
        assert_saved_hash_stops(name, |node, saved| {
            node.set_raw("eth_getTransactionByHash", reply(saved));
        })
        .await;
    }
}

#[tokio::test]
async fn a_saved_hash_mined_without_a_valid_receipt_is_not_submitted() {
    let cases: Vec<(&str, Reply)> = vec![
        ("a null receipt", Box::new(|_| Value::Null)),
        ("an empty receipt", Box::new(|_| json!({}))),
        (
            "another transaction",
            Box::new(|_| receipt_of(&hash_of(0x66), "0x1")),
        ),
        ("an odd status", Box::new(|h| receipt_of(h, "0x2"))),
        (
            "no status",
            Box::new(|h| json!({ "transactionHash": h, "note": SECRET })),
        ),
    ];
    for (name, receipt) in cases {
        assert_saved_hash_stops(name, |node, saved| {
            node.set_raw("eth_getTransactionByHash", tx_mined(saved));
            node.set_raw("eth_getTransactionReceipt", receipt(saved));
        })
        .await;
    }
}

#[tokio::test]
async fn a_saved_hash_that_reverted_is_not_submitted() {
    assert_saved_hash_stops("reverted", |node, saved| {
        node.set_raw("eth_getTransactionByHash", tx_mined(saved));
        node.set_raw("eth_getTransactionReceipt", receipt_of(saved, "0x0"));
    })
    .await;
}

#[tokio::test]
async fn a_saved_hash_with_a_node_error_is_not_submitted() {
    assert_saved_hash_stops("an unscripted node", |_, _| {}).await;
}

#[tokio::test]
async fn a_saved_hash_with_an_unreachable_node_is_not_submitted() {
    let rig = Rig::new().await;
    rig.post_ok().await;
    let saved = hash_of(0x44);
    let body = json!({ TASK_ID: saved }).to_string();
    write_private(&rig.state.path().join("fee_retries.json"), &body);
    let (dead_url, _port) = common::refused_server();
    let cmd = retry_wallet(
        &rig.wallet.keystore_path,
        &rig.wallet.password_path,
        &rig.wallet.address,
        Some(dead_url.clone()),
    );

    let err = run(&rig.ctx(), cmd).await.expect_err("no node");
    let (_, recovery) = partial_parts(err);
    let notice = recovery.notice();
    assert!(notice.contains("could not be asked"), "{notice}");
    assert!(notice.contains("Do not pay again"), "{notice}");
    assert!(!notice.contains("--discard-saved-voucher"), "{notice}");
    assert!(!notice.contains(&dead_url), "{notice}");
    assert_eq!(rig.requests("POST").await, 0);
    assert_eq!(rig.broadcasts(), 0);
    assert_eq!(
        std::fs::read_to_string(rig.state.path().join("fee_retries.json")).unwrap(),
        body
    );
}

#[tokio::test]
async fn a_saved_hash_lookup_needs_no_wallet() {
    let rig = Rig::new().await;
    rig.post_ok().await;
    let saved = hash_of(0x44);
    write_private(
        &rig.state.path().join("fee_retries.json"),
        &json!({ TASK_ID: saved }).to_string(),
    );
    rig.node.set_raw("eth_getTransactionByHash", Value::Null);
    let cmd = retry_wallet(
        "/nonexistent/keystore.json",
        "/nonexistent/password",
        &rig.wallet.address,
        Some(rig.rpc_url.clone()),
    );

    let err = run(&rig.ctx(), cmd).await.expect_err("unknown hash");
    let (_, recovery) = partial_parts(err);
    assert_eq!(recovery.signed_tx_hash, saved);
}

async fn assert_saved_hash_submitted_once(pending: bool) {
    let rig = Rig::new().await;
    let saved = hash_of(0x44);
    write_private(
        &rig.state.path().join("fee_retries.json"),
        &json!({ TASK_ID: saved }).to_string(),
    );
    if pending {
        let tx = json!({ "hash": saved, "blockNumber": null, "blockHash": null });
        rig.node.set_raw("eth_getTransactionByHash", tx);
    } else {
        node_holds(&rig.node, &saved);
    }
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .and(body_json(json!({ "submission_fee_voucher": saved })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "status": "pending_evaluation",
            "message": "ok",
        })))
        .expect(1)
        .mount(&rig.api)
        .await;

    run(&rig.ctx(), rig.cmd()).await.expect("the node holds it");
    assert_eq!(rig.requests("POST").await, 1);
    assert_eq!(rig.requests("GET").await, 0);
    assert_eq!(rig.broadcasts(), 0);
    assert_eq!(rig.journal().len(), 0);
    let asked: Vec<String> = rig.node.raw_calls().into_iter().map(|(m, _)| m).collect();
    let wanted: &[&str] = if pending {
        &["eth_getTransactionByHash"]
    } else {
        &["eth_getTransactionByHash", "eth_getTransactionReceipt"]
    };
    assert_eq!(asked, wanted);
}

#[tokio::test]
async fn a_saved_hash_the_node_holds_pending_is_submitted_once() {
    assert_saved_hash_submitted_once(true).await;
}

#[tokio::test]
async fn a_saved_hash_mined_successfully_is_submitted_once() {
    assert_saved_hash_submitted_once(false).await;
}

/// gh#459: every other dry run now opens the wallet, this one still must not
/// — there is nothing left to sign, so an absent keystore is no obstacle.
#[tokio::test]
async fn a_dry_run_with_a_saved_hash_asks_no_node() {
    let rig = Rig::new().await;
    let saved = hash_of(0x44);
    let body = json!({ TASK_ID: saved }).to_string();
    write_private(&rig.state.path().join("fee_retries.json"), &body);
    let mut ctx = rig.ctx();
    ctx.dry_run = true;
    let no_keystore = retry_wallet(
        "/nonexistent/keystore.json",
        &rig.wallet.password_path,
        &rig.wallet.address,
        Some(rig.rpc_url.clone()),
    );

    run(&ctx, no_keystore).await.expect("a dry run previews");
    assert_eq!(rig.node.request_count(), 0);
    assert_eq!(rig.node.raw_calls().len(), 0);
    assert_eq!(rig.requests("POST").await, 0);
    assert_eq!(lock_files(rig.state.path()), Vec::<String>::new());
    assert_eq!(
        std::fs::read_to_string(rig.state.path().join("fee_retries.json")).unwrap(),
        body
    );
}

#[tokio::test]
async fn a_saved_hash_check_does_not_start_while_another_run_holds_the_lock() {
    let rig = Rig::new().await;
    let saved = hash_of(0x44);
    write_private(
        &rig.state.path().join("fee_retries.json"),
        &json!({ TASK_ID: saved }).to_string(),
    );
    let _held = hold_run_lock(rig.state.path());

    let err = run(&rig.ctx(), rig.cmd()).await.expect_err("another run");
    assert_in_progress(err, "saved hash check");
    assert_eq!(rig.node.request_count(), 0);
    assert_eq!(rig.requests("POST").await, 0);
}

#[tokio::test]
async fn a_saved_hash_is_checked_through_the_deployment_node_without_an_rpc_url() {
    let api = MockServer::start().await;
    let wallet = create_test_wallet();
    let node = mount_network_config_mock(&api).await;
    let saved = hash_of(0x44);
    node_holds(&node, &saved);
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/retry-fee")))
        .and(body_json(json!({ "submission_fee_voucher": saved })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK_ID,
            "status": "pending_evaluation",
            "message": "ok",
        })))
        .expect(1)
        .mount(&api)
        .await;
    let cmd = retry_wallet(
        &wallet.keystore_path,
        &wallet.password_path,
        &wallet.address,
        None,
    );
    let mut ctx = ctx_for(&api);
    let state = state_dir(&mut ctx);
    ctx.environment = Environment::Local;
    write_private(
        &state.path().join("fee_retries.json"),
        &json!({ TASK_ID: saved }).to_string(),
    );

    run(&ctx, cmd).await.expect("the proxy node holds it");
    assert_eq!(node.sent_transactions().len(), 0);
    assert_eq!(node.raw_calls().len(), 2);
    assert_eq!(journal_in(state.path()).len(), 0);
}
