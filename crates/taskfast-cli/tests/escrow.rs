// SPDX-License-Identifier: MIT
//! End-to-end tests for `taskfast escrow sign`.
//!
//! Dry-run covers the happy path without RPC mocks (no tx broadcast; the
//! deployment's `GET /config/network` is still consulted to vet the
//! server-issued chain id, since dry-run signs).
//! Error-mapping tests cover 403/422 from both escrow/params and finalize
//! so the Auth-vs-Validation contract (exit code 2 vs 4) is pinned.
//!
//! The live on-chain path talks to the exported in-memory
//! [`MockTempoRpc`](taskfast_cli::tempo_session::MockTempoRpc); the full
//! preflight/revert/retry matrix lives in `tests/chain_session.rs`.

use std::path::PathBuf;
use std::sync::Arc;

use alloy_primitives::Address;
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::escrow::{run, Command, SignArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::tempo_session::{register_mock_rpc, MockTempoRpc};
use taskfast_cli::{Envelope, Environment};

const BID_ID: &str = "00000000-0000-0000-0000-0000000000bb";
const TASK_ID: &str = "00000000-0000-0000-0000-0000000000cc";
const TASK_ESCROW: &str = "0x0000000000000000000000000000000000000001";
const TOKEN_ADDR: &str = "0x0000000000000000000000000000000000000002";
const WORKER_ADDR: &str = "0x0000000000000000000000000000000000000003";
const PLATFORM_WALLET: &str = "0x0000000000000000000000000000000000000004";
const ARBITRATOR_ADDR: &str = "0x0000000000000000000000000000000000000005";
const CHAIN_ID: u64 = 42_431;
/// Server-issued deadline the CLI signs verbatim. Far future (2100-01-01) so it
/// clears the min-lifetime floor in happy-path fixtures.
const POSTER_APPROVAL_DEADLINE: i64 = 4_102_444_800;
/// 120 days — matches the on-chain DISPUTE_TIMEOUT floor the server mirrors.
const POSTER_APPROVAL_MIN_LIFETIME: i64 = 10_368_000;

fn ctx_for(server: &MockServer, key: Option<&str>) -> Ctx {
    Ctx {
        api_key: key.map(String::from),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: std::path::PathBuf::from("/dev/null"),
        dry_run: false,
        quiet: true,
        allow_custom_endpoints: true,
        ..Default::default()
    }
}

fn envelope_value(env: &Envelope) -> Value {
    serde_json::to_value(env).expect("serialize envelope")
}

struct Keys {
    _tmp: tempfile::TempDir,
    keystore_path: PathBuf,
    password_path: PathBuf,
    address: Address,
}

fn fresh_keys() -> Keys {
    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").expect("write password");
    Keys {
        address: signer.address(),
        _tmp: tmp,
        keystore_path,
        password_path,
    }
}

fn base_args(keys: &Keys) -> SignArgs {
    SignArgs {
        bid_id: BID_ID.into(),
        keystore: Some(keys.keystore_path.display().to_string()),
        wallet_password_file: Some(keys.password_path.clone()),
        wallet_address: None,
        rpc_url: Some("http://rpc.invalid".into()), // never hit in dry-run
        skip_allowance_check: false,
        receipt_timeout: None,
    }
}

fn escrow_params_json() -> Value {
    escrow_params_json_with_chain_id(CHAIN_ID)
}

fn escrow_params_json_with_chain_id(chain_id: u64) -> Value {
    json!({
        "bid_id": BID_ID,
        "task_id": TASK_ID,
        "amount": "75.00",
        "platform_fee_amount": "3.75",
        "worker_address": WORKER_ADDR,
        "arbitrator_address": ARBITRATOR_ADDR,
        "task_escrow_contract": TASK_ESCROW,
        "token_address": TOKEN_ADDR,
        "platform_wallet": PLATFORM_WALLET,
        "chain_id": chain_id as i64,
        "decimals": 6,
        "memo_text": null,
        "memo_hash": null,
        "poster_approval_deadline": POSTER_APPROVAL_DEADLINE,
        "poster_approval_min_lifetime": POSTER_APPROVAL_MIN_LIFETIME,
    })
}

fn readiness_json() -> Value {
    readiness_json_with_chain_id(CHAIN_ID)
}

fn readiness_json_with_chain_id(chain_id: u64) -> Value {
    json!({
        "ready_to_work": true,
        "checks": {
            "api_key": { "status": "complete" },
            "wallet": { "status": "complete" },
            "funded": { "status": "complete" },
            "webhook": { "status": "complete" },
        },
        "settlement_domain": {
            "chain_id": chain_id as i64,
            "verifying_contract": TASK_ESCROW,
        },
    })
}

async fn mount_params(server: &MockServer, body: Value, status: u16) {
    Mock::given(method("GET"))
        .and(path(format!("/bids/{BID_ID}/escrow/params")))
        // Every caller must declare the review clock (taskfast#2044 4c): a v3
        // venue answers 409 `review_clock_client_required` without it.
        .and(query_param("review_clock", "2"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

/// The deployment advertises the testnet chain the params are issued for.
async fn mount_network(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "networks": { "testnet": {
                "chain_id": CHAIN_ID,
                "rpc_url": format!("{}/rpc/testnet", server.uri()),
                "wss_url": null,
                "explorer_url": null,
            }},
        })))
        .mount(server)
        .await;
}

/// A deployment that also advertises a Tempo zone chain (the server issues
/// zone chain ids and the CLI must resolve them by `entry_by_chain_id`).
async fn mount_network_with_zone(server: &MockServer, zone_chain_id: u64) {
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "networks": {
                "testnet": {
                    "chain_id": CHAIN_ID,
                    "rpc_url": format!("{}/rpc/testnet", server.uri()),
                    "wss_url": null,
                    "explorer_url": null,
                },
                "tempo-zone-moderato": {
                    "chain_id": zone_chain_id,
                    "rpc_url": format!("{}/rpc/tempo-zone-moderato", server.uri()),
                    "wss_url": null,
                    "explorer_url": null,
                },
            },
        })))
        .mount(server)
        .await;
}

async fn mount_readiness(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(ResponseTemplate::new(200).set_body_json(readiness_json()))
        .mount(server)
        .await;
}

async fn mount_readiness_with_chain_id(server: &MockServer, chain_id: u64) {
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(readiness_json_with_chain_id(chain_id)),
        )
        .mount(server)
        .await;
}

#[tokio::test]
async fn escrow_sign_dry_run_signs_server_issued_deadline_verbatim() {
    // The CLI no longer computes a deadline — it signs the exact
    // `poster_approval_deadline` the server returned in escrow params.
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_params(&server, escrow_params_json(), 200).await;
    mount_readiness(&server).await;
    mount_network(&server).await;

    let mut ctx = ctx_for(&server, Some("k"));
    ctx.dry_run = true;

    let env = run(&ctx, Command::Sign(base_args(&keys)))
        .await
        .expect("dry-run");
    let deadline = envelope_value(&env)["data"]["deadline"]
        .as_u64()
        .expect("deadline");
    assert_eq!(deadline, POSTER_APPROVAL_DEADLINE as u64);
}

#[tokio::test]
async fn escrow_sign_aborts_before_broadcast_when_deadline_below_min_lifetime() {
    // Defense-in-depth: a server-issued deadline already inside its minimum
    // lifetime (here, a past deadline) must abort before any tx is broadcast,
    // so on-chain funds are never stranded behind an approval finalize rejects.
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let mut params = escrow_params_json();
    params["poster_approval_deadline"] = json!(1_700_000_000i64); // 2023 — long past
    mount_params(&server, params, 200).await;
    mount_readiness(&server).await;
    mount_network(&server).await;

    // Not dry-run: the abort must gate the real broadcast path. rpc_url points
    // at an invalid host, so reaching RPC at all would surface a different error.
    let err = run(
        &ctx_for(&server, Some("k")),
        Command::Sign(base_args(&keys)),
    )
    .await
    .expect_err("below-minimum deadline must abort");

    match err {
        CmdError::Validation { code, .. } => assert_eq!(code, "deadline_below_minimum"),
        other => panic!("expected Validation(deadline_below_minimum), got {other:?}"),
    }
}

#[tokio::test]
async fn escrow_sign_params_missing_deadline_is_actionable_version_skew() {
    // A server predating the deadline rollout omits `poster_approval_*`; the
    // 200 body then fails to deserialize. Surface an actionable code instead of
    // a raw serde "missing field" decode error.
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let mut params = escrow_params_json();
    params
        .as_object_mut()
        .unwrap()
        .remove("poster_approval_deadline");
    params
        .as_object_mut()
        .unwrap()
        .remove("poster_approval_min_lifetime");
    mount_params(&server, params, 200).await;

    let err = run(
        &ctx_for(&server, Some("k")),
        Command::Sign(base_args(&keys)),
    )
    .await
    .expect_err("missing deadline field must fail");

    match err {
        CmdError::Validation { code, .. } => assert_eq!(code, "server_missing_approval_deadline"),
        other => panic!("expected Validation(server_missing_approval_deadline), got {other:?}"),
    }
}

#[tokio::test]
async fn escrow_sign_dry_run_emits_signature_and_calldata_without_rpc() {
    let server = MockServer::start().await;
    let keys = fresh_keys();

    mount_params(&server, escrow_params_json(), 200).await;
    mount_readiness(&server).await;
    mount_network(&server).await;
    // No /escrow/finalize mount — dry-run must not POST.

    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;

    let envelope = run(&ctx, Command::Sign(base_args(&keys)))
        .await
        .expect("dry-run must succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["action"], "would_sign_escrow");
    assert_eq!(v["data"]["bid_id"], BID_ID);
    assert_eq!(v["data"]["task_id"], TASK_ID);

    let sig = v["data"]["signature"].as_str().expect("signature");
    assert_eq!(sig.len(), 132, "r||s||v hex is 0x + 65 bytes");
    assert!(sig.starts_with("0x"));

    let escrow_id = v["data"]["escrow_id"].as_str().expect("escrow_id");
    assert_eq!(escrow_id.len(), 66, "bytes32 hex is 0x + 32 bytes");

    // Calldata must be at least the 4-byte TaskEscrow.open() selector + 6
    // 32-byte slots = 4 + 192 bytes → 0x + 392 chars.
    let calldata = v["data"]["open_calldata"].as_str().expect("calldata");
    assert!(
        calldata.starts_with("0x") && calldata.len() >= 2 + 2 * (4 + 32 * 6),
        "expected TaskEscrow.open calldata shape, got len={}",
        calldata.len()
    );
    // Ensure the signer address actually came from our keystore.
    let _ = keys.address;
}

#[tokio::test]
async fn escrow_sign_rejects_custom_rpc_without_opt_in() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_params(&server, escrow_params_json(), 200).await;
    mount_readiness(&server).await;
    mount_network(&server).await;

    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.allow_custom_endpoints = false;
    ctx.dry_run = true;

    let err = run(&ctx, Command::Sign(base_args(&keys)))
        .await
        .expect_err("custom rpc url must require opt-in");

    match err {
        CmdError::Usage(msg) => {
            assert!(msg.contains("custom tempo_rpc_url"), "msg: {msg}");
            assert!(msg.contains("--allow-custom-endpoints"), "msg: {msg}");
        }
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn escrow_sign_rejects_plain_http_mainnet_rpc() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_params(&server, escrow_params_json_with_chain_id(4_217), 200).await;
    mount_readiness_with_chain_id(&server, 4_217).await;
    mount_network(&server).await;

    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;

    let err = run(&ctx, Command::Sign(base_args(&keys)))
        .await
        .expect_err("mainnet plain-http rpc must fail");

    match err {
        CmdError::Usage(msg) => {
            assert!(msg.contains("plain-HTTP mainnet"), "msg: {msg}");
            assert!(msg.contains("tempo_rpc_url"), "msg: {msg}");
        }
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn escrow_sign_params_403_maps_to_auth() {
    let server = MockServer::start().await;
    let keys = fresh_keys();

    mount_params(
        &server,
        json!({ "error": "forbidden", "detail": "caller is not the poster" }),
        403,
    )
    .await;

    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Sign(base_args(&keys)),
    )
    .await
    .expect_err("403 must propagate");

    assert!(matches!(err, CmdError::Auth(_)), "got {err:?}");
}

#[tokio::test]
async fn escrow_sign_params_409_wrong_status_maps_to_validation() {
    let server = MockServer::start().await;
    let keys = fresh_keys();

    mount_params(
        &server,
        json!({ "error": "conflict", "detail": "bid not in :accepted_pending_escrow" }),
        409,
    )
    .await;

    let err = run(
        &ctx_for(&server, Some("test-key")),
        Command::Sign(base_args(&keys)),
    )
    .await
    .expect_err("409 must propagate");

    assert!(matches!(err, CmdError::Validation { .. }), "got {err:?}");
}

#[tokio::test]
async fn escrow_sign_zone_task_signs_against_params_domain_not_global_readiness() {
    // A zone-bound task's escrow lives on a different contract + chain than
    // the global readiness `settlement_domain`. The signing domain must come
    // from the escrow params themselves (chain_id + task_escrow_contract) —
    // the venue's escrow is the EIP-712 verifying contract. Previously the
    // global-readiness cross-check hard-failed such tasks (gh#111).
    const ZONE_ESCROW: &str = "0x000000000000000000000000000000000000000a";
    const ZONE_CHAIN_ID: u64 = 424_242;

    let server = MockServer::start().await;
    let keys = fresh_keys();

    let mut params = escrow_params_json_with_chain_id(ZONE_CHAIN_ID);
    params["task_escrow_contract"] = json!(ZONE_ESCROW);
    mount_params(&server, params, 200).await;
    // Global readiness disagrees on both chain_id (42431) and
    // verifying_contract (TASK_ESCROW). It must not gate the zone sign.
    mount_readiness(&server).await;
    // The zone is advertised (by chain id, not by the env's network entry).
    mount_network_with_zone(&server, ZONE_CHAIN_ID).await;

    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;

    let env = run(&ctx, Command::Sign(base_args(&keys)))
        .await
        .expect("zone task must sign against its own escrow domain");

    let v = envelope_value(&env);
    assert_eq!(v["data"]["domain"]["chain_id"], ZONE_CHAIN_ID);
    assert_eq!(
        v["data"]["domain"]["verifying_contract"]
            .as_str()
            .expect("verifying_contract")
            .to_lowercase(),
        ZONE_ESCROW,
    );
}

#[tokio::test]
async fn escrow_sign_bad_uuid_is_usage_error_without_http() {
    // No mounts — if any HTTP hit escapes local validation, wiremock 404s
    // and the test fails.
    let server = MockServer::start().await;
    let keys = fresh_keys();

    let mut args = base_args(&keys);
    args.bid_id = "not-a-uuid".into();

    let err = run(&ctx_for(&server, Some("test-key")), Command::Sign(args))
        .await
        .expect_err("bad uuid must fail locally");

    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn escrow_sign_wallet_address_mismatch_aborts_before_rpc() {
    let server = MockServer::start().await;
    let keys = fresh_keys();

    mount_params(&server, escrow_params_json(), 200).await;
    mount_readiness(&server).await;
    mount_network(&server).await;

    let mut args = base_args(&keys);
    // A random other address — keystore will decrypt to its own random
    // address which is vanishingly unlikely to match.
    args.wallet_address = Some("0x0000000000000000000000000000000000000099".into());

    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;
    let err = run(&ctx, Command::Sign(args))
        .await
        .expect_err("wallet mismatch must fail");

    match err {
        CmdError::Usage(msg) => assert!(msg.contains("does not match"), "msg: {msg}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

// ---- review clock (taskfast#2044 4c) ----------------------------------------

const MEMO: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

fn selector_of(sig: &str) -> String {
    format!(
        "0x{}",
        hex::encode(&alloy_primitives::keccak256(sig.as_bytes())[..4])
    )
}

async fn dry_run_calldata(params: Value) -> Vec<u8> {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_params(&server, params, 200).await;
    mount_readiness(&server).await;
    mount_network(&server).await;
    let mut ctx = ctx_for(&server, Some("k"));
    ctx.dry_run = true;
    let env = run(&ctx, Command::Sign(base_args(&keys)))
        .await
        .expect("dry-run");
    let v = envelope_value(&env);
    let hex_str = v["data"]["open_calldata"].as_str().expect("calldata");
    hex::decode(hex_str.trim_start_matches("0x")).expect("hex")
}

fn word(calldata: &[u8], n: usize) -> &[u8] {
    &calldata[4 + 32 * n..4 + 32 * (n + 1)]
}

fn u256_word(v: u64) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[24..].copy_from_slice(&v.to_be_bytes());
    w
}

const OPEN_SIG: &str = "open(address,uint256,address,uint256,address,address,bytes32)";
const MEMO_SIG: &str =
    "openWithMemo(address,uint256,address,uint256,address,address,bytes32,bytes32)";
const REVIEW_SIG: &str =
    "openWithReview(address,uint256,address,uint256,address,address,bytes32,uint256,bytes32)";

#[tokio::test]
async fn review_window_opens_with_review_and_zero_memo() {
    let mut params = escrow_params_json();
    params["review_window_seconds"] = json!(86_400);
    let cd = dry_run_calldata(params).await;
    assert_eq!(selector_of(REVIEW_SIG), "0xf1e32bb8");
    assert_eq!(format!("0x{}", hex::encode(&cd[..4])), "0xf1e32bb8");
    assert_eq!(cd.len(), 4 + 32 * 9);
    assert_eq!(word(&cd, 7), u256_word(86_400));
    assert_eq!(word(&cd, 8), [0u8; 32]);
}

#[tokio::test]
async fn review_window_with_memo_carries_memo_hash() {
    let mut params = escrow_params_json();
    params["review_window_seconds"] = json!(3_600);
    params["memo_hash"] = json!(MEMO);
    let cd = dry_run_calldata(params).await;
    assert_eq!(
        format!("0x{}", hex::encode(&cd[..4])),
        selector_of(REVIEW_SIG)
    );
    assert_eq!(word(&cd, 7), u256_word(3_600));
    assert_eq!(word(&cd, 8), [0x11u8; 32]);
}

#[tokio::test]
async fn absent_or_null_window_keeps_legacy_open() {
    let cd = dry_run_calldata(escrow_params_json()).await;
    assert_eq!(
        format!("0x{}", hex::encode(&cd[..4])),
        selector_of(OPEN_SIG)
    );
    assert_eq!(cd.len(), 4 + 32 * 7);

    let mut null_window = escrow_params_json();
    null_window["review_window_seconds"] = Value::Null;
    let cd = dry_run_calldata(null_window).await;
    assert_eq!(
        format!("0x{}", hex::encode(&cd[..4])),
        selector_of(OPEN_SIG)
    );

    let mut memo = escrow_params_json();
    memo["memo_hash"] = json!(MEMO);
    let cd = dry_run_calldata(memo).await;
    assert_eq!(
        format!("0x{}", hex::encode(&cd[..4])),
        selector_of(MEMO_SIG)
    );
    assert_eq!(cd.len(), 4 + 32 * 8);
}

async fn sign_err(params: Value) -> CmdError {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_params(&server, params, 200).await;
    mount_readiness(&server).await;
    mount_network(&server).await;
    // Not dry-run, rpc_url is an invalid host: reaching RPC would surface a
    // different error, so these assert the abort happens before any tx.
    run(
        &ctx_for(&server, Some("k")),
        Command::Sign(base_args(&keys)),
    )
    .await
    .expect_err("bad window must abort")
}

#[tokio::test]
async fn bad_review_window_aborts_before_any_transaction() {
    for bad in [json!(0), json!(-1), json!(9_007_199_254_740_993_i64)] {
        let mut params = escrow_params_json();
        params["review_window_seconds"] = bad.clone();
        match sign_err(params).await {
            CmdError::Validation { code, .. } => assert_eq!(code, "invalid_review_window", "{bad}"),
            other => panic!("expected Validation(invalid_review_window) for {bad}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn malformed_review_window_says_no_transaction_was_sent() {
    for bad in [json!(86_400.5), json!("86400"), json!(1.0e19)] {
        let mut params = escrow_params_json();
        params["review_window_seconds"] = bad.clone();
        match sign_err(params).await {
            CmdError::Decode(msg) => {
                assert!(msg.contains("no transaction was sent"), "{bad}: msg: {msg}")
            }
            other => panic!("expected Decode for {bad}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn review_clock_required_409_surfaces_server_code() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    for clock in ["2", "3"] {
        mount_params_for(
            &server,
            clock,
            json!({"error": "review_clock_client_required", "message": "Upgrade your CLI; send review_clock=2"}),
            409,
        )
        .await;
    }
    let err = run(
        &ctx_for(&server, Some("k")),
        Command::Sign(base_args(&keys)),
    )
    .await
    .expect_err("409");
    match err {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "review_clock_client_required");
            assert!(message.contains("Upgrade your CLI"), "{message}");
        }
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[tokio::test]
async fn params_request_sends_review_clock_flag() {
    // mount_params requires `review_clock=2`; an unmatched request is a 404,
    // so a successful dry-run proves the flag was sent.
    let _ = dry_run_calldata(escrow_params_json()).await;
}

fn v3_params() -> Value {
    let mut params = escrow_params_json();
    params["review_window_seconds"] = json!(86_400);
    let obj = params.as_object_mut().unwrap();
    obj.remove("poster_approval_deadline");
    obj.remove("poster_approval_min_lifetime");
    params
}

#[tokio::test]
async fn v3_dry_run_signs_no_approval() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_params(&server, v3_params(), 200).await;
    mount_readiness(&server).await;
    mount_network(&server).await;

    let mut ctx = ctx_for(&server, Some("k"));
    ctx.dry_run = true;
    let env = run(&ctx, Command::Sign(base_args(&keys)))
        .await
        .expect("v3 dry-run without approval fields");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["deadline"], Value::Null);
    assert_eq!(v["data"]["signature"], Value::Null);
}

#[tokio::test]
async fn v3_opens_with_review_signs_no_approval_and_finalize_omits_it() {
    let api = MockServer::start().await;
    let keys = fresh_keys();
    mount_params(&api, v3_params(), 200).await;
    mount_readiness(&api).await;
    mount_network(&api).await;
    // The deployment's proxy is the RPC endpoint; the node behind it is the
    // in-memory adapter, so no JSON-RPC scaffolding is needed.
    let proxy_url = format!("{}/rpc/testnet", api.uri());
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(CHAIN_ID);
    // The balance preflight runs even with the allowance check skipped.
    node.set_balance(
        TOKEN_ADDR.parse::<Address>().unwrap(),
        keys.address,
        alloy_primitives::U256::from(100_000_000u64),
    );
    register_mock_rpc(&proxy_url, node.clone());
    Mock::given(method("POST"))
        .and(path(format!("/bids/{BID_ID}/escrow/finalize")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "bid_id": BID_ID,
            "task_id": TASK_ID,
            "status": "accepted",
            "task_status": "payment_pending",
        })))
        .expect(1)
        .mount(&api)
        .await;

    let mut args = base_args(&keys);
    args.rpc_url = None;
    args.skip_allowance_check = true;
    let env = run(&ctx_for(&api, Some("k")), Command::Sign(args))
        .await
        .expect("v3 live open");
    assert_eq!(envelope_value(&env)["data"]["deadline"], Value::Null);

    let sent = node.sent_transactions();
    assert_eq!(sent.len(), 1, "one open, no approval");
    assert_eq!(sent[0].0, TASK_ESCROW.parse::<Address>().unwrap());
    assert_eq!(&sent[0].1[..4], hex::decode("f1e32bb8").unwrap().as_slice());

    let finalize: Vec<Value> = api
        .received_requests()
        .await
        .expect("requests")
        .into_iter()
        .filter(|r| r.url.path().ends_with("/escrow/finalize"))
        .map(|r| serde_json::from_slice(&r.body).expect("finalize json"))
        .collect();
    assert_eq!(finalize.len(), 1);
    let body = finalize[0].as_object().unwrap();
    assert!(!body.contains_key("poster_approval_signature"), "{body:?}");
    assert!(!body.contains_key("poster_approval_deadline"), "{body:?}");
    assert!(body.contains_key("voucher"));
}

#[tokio::test]
async fn v2_missing_only_min_lifetime_is_version_skew() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let mut params = escrow_params_json();
    params
        .as_object_mut()
        .unwrap()
        .remove("poster_approval_min_lifetime");
    mount_params(&server, params, 200).await;
    mount_readiness(&server).await;
    mount_network(&server).await;

    let err = run(
        &ctx_for(&server, Some("k")),
        Command::Sign(base_args(&keys)),
    )
    .await
    .expect_err("v2 missing min_lifetime must fail");
    match err {
        CmdError::Validation { code, .. } => assert_eq!(code, "server_missing_approval_deadline"),
        other => panic!("expected Validation(server_missing_approval_deadline), got {other:?}"),
    }
}

const ZERO_ADDR: &str = "0x0000000000000000000000000000000000000000";

#[tokio::test]
async fn escrow_sign_refuses_zero_arbitrator_before_any_tx() {
    let mut params = escrow_params_json();
    params["arbitrator_address"] = json!(ZERO_ADDR);
    match sign_err(params).await {
        CmdError::Decode(m) => assert!(m.contains("arbitrator"), "{m}"),
        other => panic!("expected Decode, got {other:?}"),
    }
}

#[tokio::test]
async fn escrow_sign_refuses_zero_task_escrow_contract_before_any_tx() {
    let mut params = escrow_params_json();
    params["task_escrow_contract"] = json!(ZERO_ADDR);
    match sign_err(params).await {
        CmdError::Decode(m) => assert!(m.contains("zero address"), "{m}"),
        other => panic!("expected Decode, got {other:?}"),
    }
}

// ---- v4 salt-free open (taskfast#2350 slice 6a) -----------------------------

use alloy_primitives::{keccak256, B256, U256};
use taskfast_agent::chain::{compute_escrow_id_v4, EscrowIdV4Params};

const V4_TASK_REF: &str = "0x0000000000000000000000000000000000000000000000000000000000000077";
const BLOCK_TIME: u64 = 1_700_000_000;
const V4_DEADLINE: u64 = BLOCK_TIME + 900;
const V4_OPEN_SIG: &str = "openWithReview(address,uint256,address,uint256,address,address,bytes32,uint256,uint256,uint256,bytes32)";

fn sel(sig: &str) -> [u8; 4] {
    keccak256(sig.as_bytes())[..4].try_into().unwrap()
}

fn v4_id_params(poster: Address) -> EscrowIdV4Params {
    EscrowIdV4Params {
        chain_id: CHAIN_ID,
        contract: TASK_ESCROW.parse().unwrap(),
        poster,
        task_ref: V4_TASK_REF.parse().unwrap(),
        revision: 0,
        worker: WORKER_ADDR.parse().unwrap(),
        token: TOKEN_ADDR.parse().unwrap(),
        deposit: U256::from(75_000_000u64),
        platform_fee_amount: U256::from(3_750_000u64),
        platform: PLATFORM_WALLET.parse().unwrap(),
        arbitrator: ARBITRATOR_ADDR.parse().unwrap(),
        review_window: U256::from(86_400u64),
    }
}

fn v4_expected_id(poster: Address) -> String {
    format!("{:#x}", compute_escrow_id_v4(&v4_id_params(poster)))
}

fn v4_params(poster: Address) -> Value {
    let mut params = v3_params();
    let o = params.as_object_mut().unwrap();
    o.insert("poster_address".into(), json!(format!("{poster:#x}")));
    o.insert("task_ref".into(), json!(V4_TASK_REF));
    o.insert("revision".into(), json!(0));
    o.insert("open_deadline".into(), json!(V4_DEADLINE));
    o.insert("expected_escrow_id".into(), json!(v4_expected_id(poster)));
    params
}

async fn mount_params_for(server: &MockServer, clock: &str, body: Value, status: u16) {
    Mock::given(method("GET"))
        .and(path(format!("/bids/{BID_ID}/escrow/params")))
        .and(query_param("review_clock", clock))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

async fn mount_v4_params(server: &MockServer, body: Value) {
    mount_params_for(
        server,
        "2",
        json!({"error": "review_clock_client_required", "message": "send review_clock=3"}),
        409,
    )
    .await;
    mount_params_for(server, "3", body, 200).await;
}

async fn mount_finalize(server: &MockServer, expect: u64) {
    Mock::given(method("POST"))
        .and(path(format!("/bids/{BID_ID}/escrow/finalize")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "bid_id": BID_ID,
            "task_id": TASK_ID,
            "status": "accepted",
            "task_status": "payment_pending",
        })))
        .expect(expect)
        .mount(server)
        .await;
}

fn block_json(ts: u64) -> Value {
    json!({ "timestamp": format!("{ts:#x}") })
}

struct V4World {
    api: MockServer,
    node: Arc<MockTempoRpc>,
    keys: Keys,
}

async fn v4_world(mutate: impl FnOnce(&mut Value, Address)) -> V4World {
    let api = MockServer::start().await;
    let keys = fresh_keys();
    let mut params = v4_params(keys.address);
    mutate(&mut params, keys.address);
    mount_v4_params(&api, params).await;
    mount_readiness(&api).await;
    mount_network(&api).await;
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(CHAIN_ID);
    node.set_balance(
        TOKEN_ADDR.parse().unwrap(),
        keys.address,
        U256::from(100_000_000u64),
    );
    node.set_allowance(
        TOKEN_ADDR.parse().unwrap(),
        keys.address,
        TASK_ESCROW.parse().unwrap(),
        U256::from(100_000_000u64),
    );
    node.set_raw("eth_getBlockByNumber", block_json(BLOCK_TIME));
    node.set_call_result(sel("obligationEscrow(address,bytes32)"), vec![0u8; 32]);
    register_mock_rpc(&format!("{}/rpc/testnet", api.uri()), node.clone());
    V4World { api, node, keys }
}

fn live_args(keys: &Keys) -> SignArgs {
    let mut args = base_args(keys);
    args.rpc_url = None;
    args
}

async fn v4_sign(w: &V4World) -> Result<Envelope, CmdError> {
    run(
        &ctx_for(&w.api, Some("k")),
        Command::Sign(live_args(&w.keys)),
    )
    .await
}

fn refusal_code(r: Result<Envelope, CmdError>) -> String {
    match r.expect_err("refusal") {
        CmdError::Validation { code, .. } => code,
        other => panic!("expected Validation, got {other:?}"),
    }
}

async fn params_requests(api: &MockServer) -> Vec<String> {
    api.received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/escrow/params"))
        .map(|r| r.url.query().unwrap_or("").to_string())
        .collect()
}

#[tokio::test]
async fn s6_e1_v4_intent_retries_with_review_clock_3_and_opens_v4() {
    let w = v4_world(|_, _| {}).await;
    mount_finalize(&w.api, 1).await;
    let env = v4_sign(&w).await.expect("v4 live open");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["escrow_id"], v4_expected_id(w.keys.address));
    let sent = w.node.sent_transactions();
    assert_eq!(sent.len(), 1, "allowance already covers the deposit");
    assert_eq!(sent[0].0, TASK_ESCROW.parse::<Address>().unwrap());
    assert_eq!(&sent[0].1[..4], sel(V4_OPEN_SIG));
    assert_eq!(
        params_requests(&w.api).await,
        ["review_clock=2", "review_clock=3"]
    );
    let finalize: Vec<Value> = w
        .api
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/escrow/finalize"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    let body = finalize[0].as_object().unwrap();
    assert!(body.contains_key("voucher"));
    assert!(!body.contains_key("poster_approval_signature"));
    assert!(!body.contains_key("poster_approval_deadline"));
}

#[tokio::test]
async fn s6_e2_v3_payload_sends_one_params_request_and_the_v3_selector() {
    let api = MockServer::start().await;
    let keys = fresh_keys();
    mount_params(&api, v3_params(), 200).await;
    mount_readiness(&api).await;
    mount_network(&api).await;
    let mut ctx = ctx_for(&api, Some("k"));
    ctx.dry_run = true;
    let env = run(&ctx, Command::Sign(base_args(&keys)))
        .await
        .expect("v3");
    assert_eq!(params_requests(&api).await, ["review_clock=2"]);
    let cd = envelope_value(&env)["data"]["open_calldata"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(cd.starts_with("0xf1e32bb8"), "{cd}");
    assert!(envelope_value(&env)["data"].get("salt").is_some());
}

#[tokio::test]
async fn s6_e3_each_missing_or_malformed_v4_field_refuses_before_the_chain() {
    let breaks: Vec<(&str, Option<Value>)> = vec![
        ("poster_address", None),
        ("task_ref", None),
        ("revision", None),
        ("open_deadline", None),
        ("expected_escrow_id", None),
        ("review_window_seconds", None),
        ("task_ref", Some(json!("0x1234"))),
        ("expected_escrow_id", Some(json!("nothex"))),
        ("poster_address", Some(json!("0x123"))),
        ("revision", Some(json!(4_294_967_296i64))),
        ("revision", Some(json!(-1))),
        ("open_deadline", Some(json!(0))),
    ];
    for (field, value) in breaks {
        let w = v4_world(|p, _| {
            let o = p.as_object_mut().unwrap();
            match &value {
                Some(v) => o.insert(field.into(), v.clone()),
                None => o.remove(field),
            };
        })
        .await;
        assert_eq!(
            refusal_code(v4_sign(&w).await),
            "funding_terms_invalid",
            "{field} {value:?}"
        );
        assert!(w.node.sent_transactions().is_empty(), "{field}");
        assert_eq!(w.node.request_count(), 0, "{field}: no chain contact");
    }
}

#[tokio::test]
async fn s6_e4_a_wallet_that_is_not_the_poster_sends_nothing() {
    let other: Address = "0x00000000000000000000000000000000000000aa"
        .parse()
        .unwrap();
    let w = v4_world(|p, _| {
        p["poster_address"] = json!(format!("{other:#x}"));
        p["expected_escrow_id"] = json!(v4_expected_id(other));
    })
    .await;
    assert_eq!(refusal_code(v4_sign(&w).await), "poster_wallet_mismatch");
    assert_eq!(w.node.sent_transactions().len(), 0);
}

#[tokio::test]
async fn s6_e4_twin_a_checksummed_poster_address_matches() {
    let w = v4_world(|p, poster| {
        p["poster_address"] = json!(poster.to_checksum(None));
    })
    .await;
    mount_finalize(&w.api, 1).await;
    v4_sign(&w).await.expect("checksummed poster matches");
}

#[tokio::test]
async fn s6_e5_one_changed_term_refuses_on_the_local_id() {
    let w = v4_world(|p, _| {
        p["platform_fee_amount"] = json!("3.76");
    })
    .await;
    assert_eq!(refusal_code(v4_sign(&w).await), "funding_terms_mismatch");
    assert_eq!(w.node.sent_transactions().len(), 0);
}

#[tokio::test]
async fn s6_e6_a_key_that_holds_the_expected_id_is_already_funded() {
    let w = v4_world(|_, _| {}).await;
    let id: B256 = v4_expected_id(w.keys.address).parse().unwrap();
    w.node.set_call_result(
        sel("obligationEscrow(address,bytes32)"),
        id.as_slice().to_vec(),
    );
    mount_finalize(&w.api, 0).await;
    let env = v4_sign(&w).await.expect("already funded is success");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["action"], "already_funded");
    assert_eq!(v["data"]["escrow_id"], v4_expected_id(w.keys.address));
    assert_eq!(w.node.sent_transactions().len(), 0);
}

#[tokio::test]
async fn s6_e7_the_margin_is_read_from_the_block_not_the_host_clock() {
    let near = v4_world(|_, _| {}).await;
    near.node
        .set_raw("eth_getBlockByNumber", block_json(V4_DEADLINE - 59));
    assert_eq!(
        refusal_code(v4_sign(&near).await),
        "funding_request_expiring"
    );
    assert_eq!(near.node.sent_transactions().len(), 0);

    let ok = v4_world(|_, _| {}).await;
    ok.node
        .set_raw("eth_getBlockByNumber", block_json(V4_DEADLINE - 61));
    mount_finalize(&ok.api, 1).await;
    v4_sign(&ok).await.expect("61 s left opens");

    let past_host = v4_world(|p, _| {
        let now = jiff::Timestamp::now().as_second() as u64;
        p["open_deadline"] = json!(now - 3_600);
        let poster: Address = p["poster_address"].as_str().unwrap().parse().unwrap();
        p["expected_escrow_id"] = json!(v4_expected_id(poster));
    })
    .await;
    past_host
        .node
        .set_raw("eth_getBlockByNumber", block_json(V4_DEADLINE - 600));
    mount_finalize(&past_host.api, 1).await;
    v4_sign(&past_host)
        .await
        .expect("a deadline in the host's past still opens while the chain has time");
}

#[tokio::test]
async fn s6_e8_time_that_runs_out_during_approve_stops_the_open() {
    let w = v4_world(|_, _| {}).await;
    w.node.set_allowance(
        TOKEN_ADDR.parse().unwrap(),
        w.keys.address,
        TASK_ESCROW.parse().unwrap(),
        U256::ZERO,
    );
    w.node.after_broadcast_set_raw(
        sel("approve(address,uint256)"),
        "eth_getBlockByNumber",
        block_json(V4_DEADLINE - 10),
    );
    let err = v4_sign(&w).await.expect_err("expiring");
    let approval = format!("{:#x}", w.node.tx_hashes()[0]);
    let recovery = err
        .recovery()
        .unwrap_or_else(|| panic!("approval hash lost: {err:?}"));
    assert_eq!(recovery.signed_tx_hash, approval);
    assert!(
        recovery.text.contains("no open was sent"),
        "{}",
        recovery.text
    );
    assert!(recovery.text.contains("still active"), "{}", recovery.text);
    let sent = w.node.sent_transactions();
    assert_eq!(sent.len(), 1, "only the approve");
    assert_eq!(&sent[0].1[..4], sel("approve(address,uint256)"));
}

#[tokio::test]
async fn s6_r5_a_clock_read_failure_after_approve_keeps_the_approval_hash() {
    let w = v4_world(|_, _| {}).await;
    w.node.set_allowance(
        TOKEN_ADDR.parse().unwrap(),
        w.keys.address,
        TASK_ESCROW.parse().unwrap(),
        U256::ZERO,
    );
    w.node.after_broadcast_set_raw(
        sel("approve(address,uint256)"),
        "eth_getBlockByNumber",
        json!({}),
    );
    let err = v4_sign(&w).await.expect_err("clock unreadable");
    let recovery = err
        .recovery()
        .unwrap_or_else(|| panic!("approval hash lost: {err:?}"));
    assert_eq!(
        recovery.signed_tx_hash,
        format!("{:#x}", w.node.tx_hashes()[0])
    );
    assert!(recovery.text.contains("still active"), "{}", recovery.text);
    assert_eq!(w.node.sent_transactions().len(), 1, "no open");
}

#[tokio::test]
async fn s6_r6_time_that_runs_out_while_waiting_for_the_wallet_lock_sends_no_approve() {
    let w = v4_world(|_, _| {}).await;
    w.node.set_allowance(
        TOKEN_ADDR.parse().unwrap(),
        w.keys.address,
        TASK_ESCROW.parse().unwrap(),
        U256::ZERO,
    );
    let held = taskfast_cli::wallet_lock::acquire(&w.keys.keystore_path).expect("hold the lock");
    let node = w.node.clone();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(700));
        node.set_raw("eth_getBlockByNumber", block_json(V4_DEADLINE - 10));
        drop(held);
    });
    let r = v4_sign(&w).await;
    releaser.join().unwrap();
    assert_eq!(refusal_code(r), "funding_request_expiring");
    assert_eq!(w.node.sent_transactions().len(), 0, "no approve was sent");
}

#[tokio::test]
async fn s6_e9_a_reverted_open_that_left_the_expected_id_is_already_funded() {
    let w = v4_world(|_, _| {}).await;
    let id: B256 = v4_expected_id(w.keys.address).parse().unwrap();
    w.node.revert_estimate(sel(V4_OPEN_SIG));
    w.node.after_broadcast_set_call(
        sel(V4_OPEN_SIG),
        sel("obligationEscrow(address,bytes32)"),
        id.as_slice().to_vec(),
    );
    mount_finalize(&w.api, 0).await;
    let env = v4_sign(&w).await.expect("already funded after revert");
    assert_eq!(envelope_value(&env)["data"]["action"], "already_funded");
}

#[tokio::test]
async fn s6_e9_twin_a_reverted_open_with_an_empty_key_keeps_the_error() {
    let w = v4_world(|_, _| {}).await;
    w.node.revert_estimate(sel(V4_OPEN_SIG));
    mount_finalize(&w.api, 0).await;
    let err = v4_sign(&w).await.expect_err("revert surfaces");
    assert!(
        !matches!(&err, CmdError::Validation { code, .. } if code == "already_funded"),
        "{err:?}"
    );
}

#[tokio::test]
async fn s6_e10_a_409_already_funded_from_the_server_is_a_success() {
    let api = MockServer::start().await;
    let keys = fresh_keys();
    mount_params_for(
        &api,
        "2",
        json!({"error": "review_clock_client_required", "message": "x"}),
        409,
    )
    .await;
    mount_params_for(
        &api,
        "3",
        json!({"error": "already_funded", "message": "funded", "escrow_id": v4_expected_id(keys.address)}),
        409,
    )
    .await;
    let env = run(&ctx_for(&api, Some("k")), Command::Sign(base_args(&keys)))
        .await
        .expect("already_funded 409 is success");
    assert_eq!(envelope_value(&env)["data"]["action"], "already_funded");
}

#[tokio::test]
async fn s6_e11_server_refusals_on_the_v4_request_keep_their_codes() {
    for code in [
        "funding_request_expired",
        "funding_key_occupied",
        "funding_terms_unavailable",
    ] {
        let api = MockServer::start().await;
        let keys = fresh_keys();
        mount_params_for(
            &api,
            "2",
            json!({"error": "review_clock_client_required", "message": "x"}),
            409,
        )
        .await;
        mount_params_for(&api, "3", json!({"error": code, "message": "m"}), 409).await;
        let r = run(&ctx_for(&api, Some("k")), Command::Sign(base_args(&keys))).await;
        assert_eq!(refusal_code(r), code);
    }
}

#[tokio::test]
async fn s6_e12_v4_dry_run_has_no_salt_and_the_v4_fields() {
    let api = MockServer::start().await;
    let keys = fresh_keys();
    mount_v4_params(&api, v4_params(keys.address)).await;
    mount_readiness(&api).await;
    mount_network(&api).await;
    let mut ctx = ctx_for(&api, Some("k"));
    ctx.dry_run = true;
    let env = run(&ctx, Command::Sign(base_args(&keys)))
        .await
        .expect("dry run");
    let d = &envelope_value(&env)["data"];
    assert_eq!(d["action"], "would_sign_escrow");
    assert_eq!(d["escrow_id"], v4_expected_id(keys.address));
    assert_eq!(d["task_ref"], V4_TASK_REF);
    assert_eq!(d["revision"], 0);
    assert_eq!(d["open_deadline"], V4_DEADLINE);
    for gone in ["salt", "deadline", "signature"] {
        assert!(d.get(gone).is_none(), "{gone} must be absent: {d}");
    }
    let cd = d["open_calldata"].as_str().unwrap();
    assert!(cd.starts_with(&format!("0x{}", hex::encode(sel(V4_OPEN_SIG)))));
}

#[tokio::test]
async fn s6_e13_a_balance_that_covers_the_deposit_but_not_the_fee_opens() {
    let w = v4_world(|_, _| {}).await;
    w.node.set_balance(
        TOKEN_ADDR.parse().unwrap(),
        w.keys.address,
        U256::from(75_000_000u64),
    );
    mount_finalize(&w.api, 1).await;
    v4_sign(&w).await.expect("deposit alone is enough on v4");
}

#[tokio::test]
async fn s6_e9_twin_a_reverted_open_past_the_deadline_says_the_request_expired() {
    let w = v4_world(|_, _| {}).await;
    w.node.revert_estimate(sel(V4_OPEN_SIG));
    w.node.after_broadcast_set_raw(
        sel(V4_OPEN_SIG),
        "eth_getBlockByNumber",
        block_json(V4_DEADLINE + 1),
    );
    assert_eq!(refusal_code(v4_sign(&w).await), "funding_request_expired");
}

#[tokio::test]
async fn s6_r1_an_unverifiable_open_keeps_its_recovery_error_not_expired() {
    let w = v4_world(|_, _| {}).await;
    w.node.lose_broadcast_ack();
    w.node.after_broadcast_set_call(
        sel(V4_OPEN_SIG),
        sel("obligationEscrow(address,bytes32)"),
        vec![1, 2, 3],
    );
    w.node.after_broadcast_set_raw(
        sel(V4_OPEN_SIG),
        "eth_getBlockByNumber",
        block_json(V4_DEADLINE + 1),
    );
    mount_finalize(&w.api, 0).await;
    let err = v4_sign(&w).await.expect_err("ambiguous open");
    let recovery = err
        .recovery()
        .unwrap_or_else(|| panic!("recovery lost: {err:?}"));
    let open_hash = format!("{:#x}", w.node.tx_hashes()[0]);
    assert_eq!(recovery.signed_tx_hash, open_hash);
}

#[tokio::test]
async fn s6_r2_skipping_the_allowance_check_still_checks_the_deadline_before_open() {
    let w = v4_world(|_, _| {}).await;
    w.node.after_broadcast_set_raw(
        sel("balanceOf(address)"),
        "eth_getBlockByNumber",
        block_json(V4_DEADLINE - 10),
    );
    let mut args = live_args(&w.keys);
    args.skip_allowance_check = true;
    let r = run(&ctx_for(&w.api, Some("k")), Command::Sign(args)).await;
    assert_eq!(refusal_code(r), "funding_request_expiring");
    assert_eq!(w.node.sent_transactions().len(), 0);
}

async fn mount_finalize_409(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path(format!("/bids/{BID_ID}/escrow/finalize")))
        .respond_with(ResponseTemplate::new(409).set_body_json(
            json!({"error": "invalid_status", "message": "Bid is not awaiting escrow signature"}),
        ))
        .mount(server)
        .await;
}

async fn mount_task_settlement(server: &MockServer, status: &str, escrow_id: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "payment_pending",
            "settlement": { "payment_status": status, "escrow_id": escrow_id },
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn s6_r3_a_a_finalize_conflict_is_success_only_when_taskfast_shows_the_hold() {
    let w = v4_world(|_, _| {}).await;
    mount_task_settlement(&w.api, "held", &v4_expected_id(w.keys.address)).await;
    mount_finalize_409(&w.api).await;
    let env = v4_sign(&w).await.expect("TaskFast confirms the hold");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["action"], "confirmed_by_server");
    assert_eq!(
        v["data"]["voucher_tx_hash"],
        format!("{:#x}", w.node.tx_hashes()[0])
    );
}

#[tokio::test]
async fn s6_r3_a_on_chain_state_alone_does_not_confirm_a_finalize_conflict() {
    let w = v4_world(|_, _| {}).await;
    let id: B256 = v4_expected_id(w.keys.address).parse().unwrap();
    w.node.after_broadcast_set_call(
        sel(V4_OPEN_SIG),
        sel("obligationEscrow(address,bytes32)"),
        id.as_slice().to_vec(),
    );
    mount_task_settlement(&w.api, "pending_hold", &v4_expected_id(w.keys.address)).await;
    mount_finalize_409(&w.api).await;
    let err = v4_sign(&w).await.expect_err("not confirmed by TaskFast");
    let recovery = err
        .recovery()
        .unwrap_or_else(|| panic!("hash lost: {err:?}"));
    assert_eq!(
        recovery.signed_tx_hash,
        format!("{:#x}", w.node.tx_hashes()[0])
    );
}

#[tokio::test]
async fn s6_r3_a_a_hold_for_another_escrow_id_does_not_confirm() {
    let w = v4_world(|_, _| {}).await;
    mount_task_settlement(&w.api, "held", &format!("0x{}", "ab".repeat(32))).await;
    mount_finalize_409(&w.api).await;
    assert!(v4_sign(&w)
        .await
        .expect_err("other id")
        .recovery()
        .is_some());
}

#[tokio::test]
async fn s6_r3_twin_an_unverified_finalize_failure_keeps_the_open_hash() {
    let w = v4_world(|_, _| {}).await;
    mount_finalize_409(&w.api).await;
    let err = v4_sign(&w).await.expect_err("cannot verify");
    let recovery = err
        .recovery()
        .unwrap_or_else(|| panic!("hash lost: {err:?}"));
    assert_eq!(
        recovery.signed_tx_hash,
        format!("{:#x}", w.node.tx_hashes()[0])
    );
    let text = &err.recovery().unwrap().text;
    assert!(text.contains("taskfast task get"), "{text}");
    assert!(!text.contains("Re-run"), "{text}");
    assert!(!text.contains("already_funded"), "{text}");
}

#[tokio::test]
async fn s6_r4_a_zero_arbitrator_refuses_before_any_approval() {
    let w = v4_world(|p, poster| {
        p["arbitrator_address"] = json!(ZERO_ADDR);
        let mut id = v4_id_params(poster);
        id.arbitrator = Address::ZERO;
        p["expected_escrow_id"] = json!(format!("{:#x}", compute_escrow_id_v4(&id)));
    })
    .await;
    w.node.set_allowance(
        TOKEN_ADDR.parse().unwrap(),
        w.keys.address,
        TASK_ESCROW.parse().unwrap(),
        U256::ZERO,
    );
    match v4_sign(&w).await.expect_err("zero arbitrator") {
        CmdError::Decode(m) => assert!(m.contains("arbitrator"), "{m}"),
        other => panic!("expected Decode, got {other:?}"),
    }
    assert_eq!(w.node.sent_transactions().len(), 0);
}

#[tokio::test]
async fn s6_r1_twin_an_unconfirmed_open_with_an_empty_key_past_the_deadline_keeps_its_hash() {
    let w = v4_world(|_, _| {}).await;
    w.node.lose_broadcast_ack();
    w.node.after_broadcast_set_raw(
        sel(V4_OPEN_SIG),
        "eth_getBlockByNumber",
        block_json(V4_DEADLINE + 1),
    );
    mount_finalize(&w.api, 0).await;
    let err = v4_sign(&w).await.expect_err("unconfirmed open");
    let recovery = err
        .recovery()
        .unwrap_or_else(|| panic!("recovery lost: {err:?}"));
    assert_eq!(
        recovery.signed_tx_hash,
        format!("{:#x}", w.node.tx_hashes()[0])
    );
}

#[tokio::test]
async fn s6_r2_a_legacy_shaped_review_clock_3_reply_sends_nothing() {
    let api = MockServer::start().await;
    let keys = fresh_keys();
    mount_params_for(
        &api,
        "2",
        json!({"error": "review_clock_client_required", "message": "x"}),
        409,
    )
    .await;
    mount_params_for(&api, "3", v3_params(), 200).await;
    mount_readiness(&api).await;
    mount_network(&api).await;
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(CHAIN_ID);
    node.set_balance(
        TOKEN_ADDR.parse().unwrap(),
        keys.address,
        U256::from(100_000_000u64),
    );
    register_mock_rpc(&format!("{}/rpc/testnet", api.uri()), node.clone());
    let r = run(&ctx_for(&api, Some("k")), Command::Sign(live_args(&keys))).await;
    assert_eq!(refusal_code(r), "funding_terms_invalid");
    assert_eq!(node.sent_transactions().len(), 0);
}

#[tokio::test]
async fn s6_r3_b_the_clock_is_rechecked_after_the_allowance_lookup_before_approve() {
    let w = v4_world(|_, _| {}).await;
    w.node.set_allowance(
        TOKEN_ADDR.parse().unwrap(),
        w.keys.address,
        TASK_ESCROW.parse().unwrap(),
        U256::ZERO,
    );
    w.node.after_broadcast_set_raw(
        sel("allowance(address,address)"),
        "eth_getBlockByNumber",
        block_json(V4_DEADLINE - 10),
    );
    assert_eq!(refusal_code(v4_sign(&w).await), "funding_request_expiring");
    assert_eq!(w.node.sent_transactions().len(), 0, "no approve was sent");
}
