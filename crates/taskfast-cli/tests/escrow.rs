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
        rpc_url: Some(mock_node_url()),
        skip_allowance_check: false,
        receipt_timeout: None,
    }
}

/// A `--rpc-url` served by a fresh in-memory node on the params' chain. A dry
/// run checks the node as the live path does (gh#459), so an override that
/// nothing answers is no longer a free choice for a dry-run fixture. The host
/// is deliberately not loopback, so the endpoint guards still judge it as a
/// custom off-host endpoint.
fn mock_node_url() -> String {
    let url = format!("http://node-{}/", uuid::Uuid::new_v4().simple());
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(CHAIN_ID);
    register_mock_rpc(&url, node);
    url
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
        .and(query_param("review_clock", "3"))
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
async fn escrow_sign_rejects_custom_rpc_without_opt_in() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_params(&server, v4_params(keys.address), 200).await;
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
    mount_params(&server, v4_params_on(keys.address, 4_217), 200).await;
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
async fn escrow_sign_wallet_address_mismatch_is_refused_before_any_send() {
    let server = MockServer::start().await;
    let keys = fresh_keys();

    mount_params(&server, v4_params(keys.address), 200).await;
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

#[tokio::test]
async fn review_clock_required_409_surfaces_server_code() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_params_for(
        &server,
        "3",
        json!({"error": "review_clock_client_required", "message": "Upgrade your CLI; send review_clock=3"}),
        409,
    )
    .await;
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

fn v3_params() -> Value {
    let mut params = escrow_params_json();
    params["review_window_seconds"] = json!(86_400);
    let obj = params.as_object_mut().unwrap();
    obj.remove("poster_approval_deadline");
    obj.remove("poster_approval_min_lifetime");
    params
}

const ZERO_ADDR: &str = "0x0000000000000000000000000000000000000000";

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
    v4_id_params_on(poster, CHAIN_ID)
}

fn v4_id_params_on(poster: Address, chain_id: u64) -> EscrowIdV4Params {
    EscrowIdV4Params {
        chain_id,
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
    v4_params_on(poster, CHAIN_ID)
}

fn v4_params_on(poster: Address, chain_id: u64) -> Value {
    let mut params = v3_params();
    params["chain_id"] = json!(chain_id as i64);
    let o = params.as_object_mut().unwrap();
    o.insert("poster_address".into(), json!(format!("{poster:#x}")));
    o.insert("task_ref".into(), json!(V4_TASK_REF));
    o.insert("revision".into(), json!(0));
    o.insert("open_deadline".into(), json!(V4_DEADLINE));
    o.insert(
        "expected_escrow_id".into(),
        json!(format!(
            "{:#x}",
            compute_escrow_id_v4(&v4_id_params_on(poster, chain_id))
        )),
    );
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
async fn s6_e1_v4_intent_fetches_params_once_with_review_clock_3_and_opens_v4() {
    let w = v4_world(|_, _| {}).await;
    mount_finalize(&w.api, 1).await;
    let env = v4_sign(&w).await.expect("v4 live open");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["escrow_id"], v4_expected_id(w.keys.address));
    let sent = w.node.sent_transactions();
    assert_eq!(sent.len(), 1, "allowance already covers the deposit");
    assert_eq!(sent[0].0, TASK_ESCROW.parse::<Address>().unwrap());
    assert_eq!(&sent[0].1[..4], sel(V4_OPEN_SIG));
    assert_eq!(params_requests(&w.api).await, ["review_clock=3"]);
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
    let Err(CmdError::Validation { code, message }) = r else {
        panic!("expected Validation, got {r:?}");
    };
    assert_eq!(code, "funding_terms_invalid");
    assert_eq!(
        message,
        "server answered review_clock=3 without the v4 funding terms; no transaction was sent"
    );
    assert_eq!(node.request_count(), 0);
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
