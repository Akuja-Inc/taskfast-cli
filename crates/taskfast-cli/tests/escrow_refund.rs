// SPDX-License-Identifier: MIT
//! `escrow refund` (taskfast#3218, ADR 0030). wiremock serves the API; the chain
//! is the in-memory [`MockTempoRpc`] registered at the deployment's proxy URL.
//! The command decides from chain state, not from the server's `next_step`.

use std::path::PathBuf;
use std::sync::Arc;

use alloy_primitives::{Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_agent::chain::{
    execute_refund_calldata, get_escrow_calldata, refund_calldata, refund_requested_at_calldata,
};
use taskfast_cli::cmd::{escrow, CmdError, Ctx};
use taskfast_cli::tempo_session::{register_mock_rpc, MockTempoRpc};
use taskfast_cli::{Envelope, Environment};

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";
const CONTRACT: &str = "0x0000000000000000000000000000000000000001";
const ESCROW_ID: &str = "0xabababababababababababababababababababababababababababababababab";
const CHAIN_ID: i64 = 42_431;
const DELAY: u64 = 604_800;
const NOW: u64 = 1_800_000_000;

const OPEN: u8 = 1;
const PENDING_REFUND: u8 = 2;
const REFUNDED: u8 = 4;

fn escrow_id() -> B256 {
    ESCROW_ID.parse().unwrap()
}

fn sel(calldata: Vec<u8>) -> [u8; 4] {
    calldata[..4].try_into().unwrap()
}

fn ctx_for(server: &MockServer) -> Ctx {
    Ctx {
        api_key: Some("k".into()),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: PathBuf::from("/dev/null"),
        quiet: true,
        allow_custom_endpoints: true,
        ..Default::default()
    }
}

fn val(env: &Envelope) -> Value {
    serde_json::to_value(env).unwrap()
}

struct Keys {
    _tmp: tempfile::TempDir,
    keystore: PathBuf,
    password: PathBuf,
    address: Address,
}

fn fresh_keys() -> Keys {
    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().unwrap();
    let keystore = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore, "pw").unwrap();
    let password = tmp.path().join("pw");
    std::fs::write(&password, b"pw").unwrap();
    Keys {
        address: signer.address(),
        _tmp: tmp,
        keystore,
        password,
    }
}

fn word(n: u64) -> Vec<u8> {
    U256::from(n).to_be_bytes::<32>().to_vec()
}

fn addr_word(a: Address) -> Vec<u8> {
    let mut w = vec![0u8; 12];
    w.extend_from_slice(a.as_slice());
    w
}

struct Chain {
    poster: Address,
    state: u8,
    requested_at: u64,
}

fn mount_chain(server: &MockServer, c: &Chain) -> Arc<MockTempoRpc> {
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(CHAIN_ID as u64);
    let mut get_escrow = addr_word(c.poster);
    get_escrow.extend(word(0));
    for _ in 0..5 {
        get_escrow.extend(word(0));
    }
    get_escrow.extend(word(u64::from(c.state)));
    node.set_call_result(sel(get_escrow_calldata(escrow_id())), get_escrow);
    node.set_call_result(
        sel(refund_requested_at_calldata(escrow_id())),
        word(c.requested_at),
    );
    node.set_raw(
        "eth_getBlockByNumber",
        json!({"timestamp": format!("0x{NOW:x}")}),
    );
    register_mock_rpc(&format!("{}/rpc", server.uri()), node.clone());
    node
}

async fn mount_api(server: &MockServer, route: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/payment/refund")))
        .respond_with(route)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "networks": {"testnet": {
                "chain_id": CHAIN_ID,
                "rpc_url": format!("{}/rpc", server.uri()),
                "wss_url": null,
                "explorer_url": "https://explore.testnet.tempo.xyz",
            }}
        })))
        .mount(server)
        .await;
}

fn plan(next_step: &str) -> ResponseTemplate {
    plan_with(TASK_ID, DELAY as i64, next_step)
}

fn plan_with(task_id: &str, delay: i64, next_step: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "task_id": task_id,
        "payment_id": "00000000-0000-0000-0000-0000000000bb",
        "payment_status": "refund_pending",
        "escrow_id": ESCROW_ID,
        "task_escrow_contract": CONTRACT,
        "chain_id": CHAIN_ID,
        "refund_requested_at": null,
        "refund_delay_seconds": delay,
        "executable_at": null,
        "next_step": next_step,
    }))
}

fn error_body(status: u16, code: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({"error": code, "message": code}))
}

async fn serve(server: &MockServer, route: ResponseTemplate, c: Chain) -> Arc<MockTempoRpc> {
    mount_api(server, route).await;
    mount_chain(server, &c)
}

fn args(keys: Option<&Keys>) -> escrow::RefundArgs {
    escrow::RefundArgs {
        task_id: TASK_ID.into(),
        keystore: keys.map(|k| k.keystore.display().to_string()),
        wallet_password_file: keys.map(|k| k.password.clone()),
        wallet_address: None,
        rpc_url: None,
        receipt_timeout: None,
    }
}

async fn run(server: &MockServer, keys: Option<&Keys>, dry: bool) -> Result<Envelope, CmdError> {
    let mut ctx = ctx_for(server);
    ctx.dry_run = dry;
    escrow::run(&ctx, escrow::Command::Refund(args(keys))).await
}

fn sent(node: &MockTempoRpc) -> Vec<(Address, Vec<u8>)> {
    node.sent_transactions()
        .into_iter()
        .map(|(to, data)| (to, data.to_vec()))
        .collect()
}

#[tokio::test]
async fn no_request_yet_sends_refund_and_reports_the_earliest_execute_time() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("request"),
        Chain {
            poster: keys.address,
            state: OPEN,
            requested_at: 0,
        },
    )
    .await;
    node.after_broadcast_set_call(
        sel(refund_calldata(escrow_id())),
        sel(refund_requested_at_calldata(escrow_id())),
        word(NOW),
    );
    let v = val(&run(&server, Some(&keys), false).await.expect("refund sent"));
    assert_eq!(v["data"]["action"], "refund_submitted");
    assert_eq!(v["data"]["executable_at"], NOW + DELAY);
    assert!(v["data"]["tx_hash"].as_str().unwrap().starts_with("0x"));
    assert_eq!(
        sent(&node),
        vec![(
            CONTRACT.parse::<Address>().unwrap(),
            refund_calldata(escrow_id())
        )]
    );
}

#[tokio::test]
async fn requested_before_the_delay_sends_nothing_and_reports_time_left() {
    let server = MockServer::start().await;
    let node = serve(
        &server,
        plan("wait"),
        Chain {
            poster: Address::repeat_byte(7),
            state: PENDING_REFUND,
            requested_at: NOW - 100,
        },
    )
    .await;
    let v = val(&run(&server, None, false).await.expect("waiting is success"));
    assert_eq!(v["data"]["action"], "waiting");
    assert_eq!(v["data"]["executable_at"], NOW - 100 + DELAY);
    assert_eq!(v["data"]["seconds_left"], DELAY - 100);
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn requested_and_delay_passed_sends_execute_refund() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("execute"),
        Chain {
            poster: Address::repeat_byte(7),
            state: PENDING_REFUND,
            requested_at: NOW - DELAY,
        },
    )
    .await;
    let v = val(&run(&server, Some(&keys), false)
        .await
        .expect("execute sent"));
    assert_eq!(v["data"]["action"], "execute_refund_submitted");
    assert!(v["data"]["tx_hash"].as_str().unwrap().starts_with("0x"));
    assert_eq!(
        sent(&node),
        vec![(
            CONTRACT.parse::<Address>().unwrap(),
            execute_refund_calldata(escrow_id())
        )]
    );
}

#[tokio::test]
async fn server_next_step_is_only_a_hint_chain_state_wins() {
    let server = MockServer::start().await;
    let node = serve(
        &server,
        plan("execute"),
        Chain {
            poster: Address::repeat_byte(7),
            state: PENDING_REFUND,
            requested_at: NOW - 10,
        },
    )
    .await;
    let v = val(&run(&server, None, false).await.unwrap());
    assert_eq!(v["data"]["action"], "waiting");
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn second_run_after_the_refund_sends_no_tx_and_needs_no_wallet() {
    let server = MockServer::start().await;
    let node = serve(
        &server,
        error_body(409, "refund_not_pending"),
        Chain {
            poster: Address::repeat_byte(7),
            state: REFUNDED,
            requested_at: 0,
        },
    )
    .await;
    let v = val(&run(&server, None, false)
        .await
        .expect("nothing to do is success"));
    assert_eq!(v["data"]["action"], "refund_not_pending");
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn refunded_on_chain_while_server_lags_sends_nothing() {
    let server = MockServer::start().await;
    let node = serve(
        &server,
        plan("wait"),
        Chain {
            poster: Address::repeat_byte(7),
            state: REFUNDED,
            requested_at: NOW - DELAY,
        },
    )
    .await;
    let v = val(&run(&server, None, false).await.unwrap());
    assert_eq!(v["data"]["action"], "already_refunded");
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn non_poster_is_refused_by_the_server_before_any_chain_touch() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        error_body(403, "forbidden"),
        Chain {
            poster: keys.address,
            state: OPEN,
            requested_at: 0,
        },
    )
    .await;
    let err = run(&server, Some(&keys), false).await.unwrap_err();
    assert!(matches!(err, CmdError::Auth(_)), "{err:?}");
    assert_eq!(sent(&node), vec![]);
    assert_eq!(node.raw_calls(), vec![]);
}

#[tokio::test]
async fn wallet_that_is_not_the_escrow_poster_sends_nothing() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("request"),
        Chain {
            poster: Address::repeat_byte(7),
            state: OPEN,
            requested_at: 0,
        },
    )
    .await;
    let err = run(&server, Some(&keys), false).await.unwrap_err();
    match err {
        CmdError::Validation { code, .. } => assert_eq!(code, "not_escrow_poster"),
        other => panic!("expected Validation, got {other:?}"),
    }
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn escrow_in_another_state_is_refused() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("request"),
        Chain {
            poster: keys.address,
            state: 5,
            requested_at: 0,
        },
    )
    .await;
    let err = run(&server, Some(&keys), false).await.unwrap_err();
    match err {
        CmdError::Validation { code, .. } => assert_eq!(code, "escrow_not_refundable"),
        other => panic!("expected Validation, got {other:?}"),
    }
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn dry_run_builds_the_refund_call_and_sends_nothing() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("request"),
        Chain {
            poster: keys.address,
            state: OPEN,
            requested_at: 0,
        },
    )
    .await;
    let v = val(&run(&server, Some(&keys), true).await.expect("dry-run"));
    assert_eq!(v["data"]["action"], "would_refund");
    assert_eq!(
        v["data"]["calldata"],
        format!("0x{}", hex::encode(refund_calldata(escrow_id())))
    );
    assert_eq!(sent(&node), vec![]);
}

fn escrow_with_state(poster: Address, state: u8) -> Vec<u8> {
    let mut raw = addr_word(poster);
    for _ in 0..6 {
        raw.extend(word(0));
    }
    raw.extend(word(u64::from(state)));
    raw
}

async fn requests_to(server: &MockServer, p: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == p)
        .count()
}

fn code_of(e: &CmdError) -> &str {
    match e {
        CmdError::Validation { code, .. } => code,
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[tokio::test]
async fn confirmed_refund_keeps_its_hash_when_the_time_read_back_fails() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("request"),
        Chain {
            poster: keys.address,
            state: OPEN,
            requested_at: 0,
        },
    )
    .await;
    node.set_call_revert(sel(refund_requested_at_calldata(escrow_id())));
    let v = val(&run(&server, Some(&keys), false)
        .await
        .expect("request landed"));
    assert_eq!(v["data"]["action"], "refund_submitted");
    assert!(v["data"]["tx_hash"].as_str().unwrap().starts_with("0x"));
    assert_eq!(v["data"]["executable_at"], Value::Null);
    assert!(v["data"]["warning"].as_str().unwrap().contains("tx_hash"));
    assert_eq!(sent(&node).len(), 1);
}

#[tokio::test]
async fn confirmed_refund_with_a_zero_read_back_reports_the_time_unavailable() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("request"),
        Chain {
            poster: keys.address,
            state: OPEN,
            requested_at: 0,
        },
    )
    .await;
    let v = val(&run(&server, Some(&keys), false)
        .await
        .expect("request landed"));
    assert_eq!(v["data"]["executable_at"], Value::Null);
    assert!(v["data"]["warning"].is_string());
    assert_eq!(sent(&node).len(), 1);
}

#[tokio::test]
async fn plan_for_another_task_is_refused_before_any_chain_call() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan_with(
            "00000000-0000-0000-0000-0000000000cc",
            DELAY as i64,
            "request",
        ),
        Chain {
            poster: keys.address,
            state: OPEN,
            requested_at: 0,
        },
    )
    .await;
    let err = run(&server, Some(&keys), false).await.unwrap_err();
    assert_eq!(code_of(&err), "refund_plan_invalid");
    assert_eq!(requests_to(&server, "/config/network").await, 0);
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn negative_delay_is_refused_as_an_invalid_plan() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan_with(TASK_ID, -1, "request"),
        Chain {
            poster: keys.address,
            state: OPEN,
            requested_at: 0,
        },
    )
    .await;
    let err = run(&server, Some(&keys), false).await.unwrap_err();
    assert_eq!(code_of(&err), "refund_plan_invalid");
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn refunded_by_the_keeper_before_our_send_is_a_no_op_after_a_fresh_read() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("execute"),
        Chain {
            poster: keys.address,
            state: PENDING_REFUND,
            requested_at: NOW - DELAY,
        },
    )
    .await;
    node.after_broadcast_set_call(
        sel(refund_requested_at_calldata(escrow_id())),
        sel(get_escrow_calldata(escrow_id())),
        escrow_with_state(keys.address, REFUNDED),
    );
    let v = val(&run(&server, Some(&keys), false).await.expect("no-op"));
    assert_eq!(v["data"]["action"], "already_refunded");
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn escrow_that_leaves_the_planned_state_for_another_is_refused_unsent() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("execute"),
        Chain {
            poster: keys.address,
            state: PENDING_REFUND,
            requested_at: NOW - DELAY,
        },
    )
    .await;
    node.after_broadcast_set_call(
        sel(refund_requested_at_calldata(escrow_id())),
        sel(get_escrow_calldata(escrow_id())),
        escrow_with_state(keys.address, OPEN),
    );
    let err = run(&server, Some(&keys), false).await.unwrap_err();
    assert_eq!(code_of(&err), "escrow_state_changed");
    assert_eq!(sent(&node), vec![]);
}

fn queue_states(node: &MockTempoRpc, poster: Address, states: &[u8]) {
    node.queue_call_results(
        sel(get_escrow_calldata(escrow_id())),
        states
            .iter()
            .map(|state| escrow_with_state(poster, *state))
            .collect(),
    );
}

#[tokio::test]
async fn refund_requested_by_another_run_before_our_send_is_reported_not_failed() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("request"),
        Chain {
            poster: keys.address,
            state: PENDING_REFUND,
            requested_at: NOW - 100,
        },
    )
    .await;
    queue_states(&node, keys.address, &[OPEN, PENDING_REFUND]);
    let v = val(&run(&server, Some(&keys), false).await.expect("no-op"));
    assert_eq!(v["data"]["action"], "refund_already_requested");
    assert_eq!(v["data"]["executable_at"], NOW - 100 + DELAY);
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn request_replaced_under_the_lock_stops_the_execute_send() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    let node = serve(
        &server,
        plan("execute"),
        Chain {
            poster: keys.address,
            state: PENDING_REFUND,
            requested_at: NOW - 10,
        },
    )
    .await;
    node.queue_call_results(
        sel(refund_requested_at_calldata(escrow_id())),
        vec![word(NOW - DELAY)],
    );
    let err = run(&server, Some(&keys), false).await.unwrap_err();
    assert_eq!(code_of(&err), "escrow_state_changed");
    assert_eq!(sent(&node), vec![]);
}
