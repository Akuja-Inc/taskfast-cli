// SPDX-License-Identifier: MIT
//! `task cancel` asks the poster wallet for `refund` after a successful cancel
//! (taskfast#3218, ADR 0030). wiremock serves the API; the chain is the
//! in-memory [`MockTempoRpc`] registered at the deployment's proxy URL.

use std::path::PathBuf;
use std::sync::Arc;

use alloy_primitives::{Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_agent::chain::{get_escrow_calldata, refund_calldata, refund_requested_at_calldata};
use taskfast_cli::cmd::task::{self, CancelArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::exit::ExitCode;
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
    ResponseTemplate::new(200).set_body_json(json!({
        "task_id": TASK_ID,
        "payment_id": "00000000-0000-0000-0000-0000000000bb",
        "payment_status": "refund_pending",
        "escrow_id": ESCROW_ID,
        "task_escrow_contract": CONTRACT,
        "chain_id": CHAIN_ID,
        "refund_requested_at": null,
        "refund_delay_seconds": DELAY,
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

async fn mount_cancel(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/cancel")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": TASK_ID,
            "status": "cancelled",
        })))
        .mount(server)
        .await;
}

fn cancel_args(keys: Option<&Keys>) -> CancelArgs {
    CancelArgs {
        id: TASK_ID.into(),
        keystore: keys.map(|k| k.keystore.display().to_string()),
        wallet_password_file: keys.map(|k| k.password.clone()),
        ..Default::default()
    }
}

async fn cancel(server: &MockServer, keys: Option<&Keys>, dry: bool) -> Result<Envelope, CmdError> {
    let mut ctx = ctx_for(server);
    ctx.dry_run = dry;
    task::run(&ctx, task::Command::Cancel(cancel_args(keys))).await
}

async fn posts_to(server: &MockServer, suffix: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with(suffix))
        .count()
}

fn sent(node: &MockTempoRpc) -> Vec<(Address, Vec<u8>)> {
    node.sent_transactions()
        .into_iter()
        .map(|(to, data)| (to, data.to_vec()))
        .collect()
}

#[tokio::test]
async fn cancel_then_requests_refund_from_the_poster_wallet() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_cancel(&server).await;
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
    let v = val(&cancel(&server, Some(&keys), false)
        .await
        .expect("cancel ok"));
    assert_eq!(v["data"]["status"], "cancelled");
    assert_eq!(v["data"]["refund"]["action"], "refund_submitted");
    assert_eq!(v["data"]["refund"]["executable_at"], NOW + DELAY);
    assert_eq!(
        sent(&node),
        vec![(
            CONTRACT.parse::<Address>().unwrap(),
            refund_calldata(escrow_id())
        )]
    );
    assert_eq!(posts_to(&server, "/cancel").await, 1);
}

#[tokio::test]
async fn cancel_of_an_unfunded_task_sends_nothing_and_needs_no_wallet() {
    let server = MockServer::start().await;
    mount_cancel(&server).await;
    let node = serve(
        &server,
        error_body(409, "refund_not_pending"),
        Chain {
            poster: Address::repeat_byte(7),
            state: OPEN,
            requested_at: 0,
        },
    )
    .await;
    let v = val(&cancel(&server, None, false).await.expect("cancel ok"));
    assert_eq!(v["data"]["status"], "cancelled");
    assert_eq!(v["data"]["refund"]["action"], "refund_not_pending");
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn cancel_followed_by_an_unmatched_refund_route_exits_10() {
    let server = MockServer::start().await;
    mount_cancel(&server).await;
    let err = cancel(&server, None, false).await.unwrap_err();
    assert!(
        matches!(&err, CmdError::CancelledRefundNotRequested { message, .. }
            if message.contains(&format!("taskfast escrow refund {TASK_ID}"))),
        "{err:?}"
    );
    assert_eq!(err.exit_code(), ExitCode::CancelledRefundNotRequested);
}

#[tokio::test]
async fn cancel_followed_by_the_servers_404_not_found_exits_10() {
    let server = MockServer::start().await;
    mount_cancel(&server).await;
    let node = serve(
        &server,
        error_body(404, "not_found"),
        Chain {
            poster: Address::repeat_byte(7),
            state: OPEN,
            requested_at: 0,
        },
    )
    .await;
    let err = cancel(&server, None, false).await.unwrap_err();
    assert_eq!(err.exit_code(), ExitCode::CancelledRefundNotRequested);
    assert!(err
        .to_string()
        .contains(&format!("taskfast escrow refund {TASK_ID}")));
    assert_eq!(posts_to(&server, "/cancel").await, 1);
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn cancel_with_a_rate_limited_refund_lookup_keeps_the_retry_delay() {
    let server = MockServer::start().await;
    mount_cancel(&server).await;
    mount_api(
        &server,
        ResponseTemplate::new(429)
            .insert_header("Retry-After", "17")
            .set_body_json(json!({"error": "rate_limited", "message": "slow down"})),
    )
    .await;
    let err = cancel(&server, None, false).await.unwrap_err();
    assert_eq!(err.exit_code(), ExitCode::CancelledRefundNotRequested);
    assert_eq!(err.retry_after(), Some(std::time::Duration::from_secs(17)));
    let envelope = Envelope::error(Environment::Local, false, &err);
    let json = envelope.error_json(&err);
    assert_eq!(json["error"]["code"], "cancelled_refund_not_requested");
    assert_eq!(json["error"]["retry_after_seconds"], 17);
}

#[tokio::test]
async fn cancel_with_a_lost_broadcast_ack_says_unconfirmed_and_keeps_the_hash() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_cancel(&server).await;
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
    node.lose_broadcast_ack();
    let err = cancel(&server, Some(&keys), false).await.unwrap_err();
    assert_eq!(err.exit_code(), ExitCode::CancelledRefundNotRequested);
    let message = err.to_string();
    assert!(message.contains("UNCONFIRMED"), "{message}");
    assert!(!message.contains("was NOT requested"), "{message}");
    assert!(
        message.contains(&format!("taskfast escrow refund {TASK_ID}")),
        "{message}"
    );
    let recovery = err.recovery().expect("signed hash kept");
    assert!(recovery.signed_tx_hash.starts_with("0x"));
    let json = Envelope::error(Environment::Local, false, &err).error_json(&err);
    assert_eq!(json["error"]["code"], "cancelled_refund_not_requested");
    assert_eq!(
        json["error"]["partial"]["signed_tx_hash"],
        recovery.signed_tx_hash
    );
    let notice = recovery.notice();
    assert!(notice.contains(&recovery.signed_tx_hash), "{notice}");
    assert!(notice.contains("check only that transaction"), "{notice}");
    assert!(
        notice.contains(&format!("taskfast escrow refund {TASK_ID}")),
        "{notice}"
    );
}

#[tokio::test]
async fn cancel_with_the_refund_already_requested_and_due_reports_it_and_sends_nothing() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_cancel(&server).await;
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
    let v = val(&cancel(&server, Some(&keys), false)
        .await
        .expect("cancel ok"));
    assert_eq!(v["data"]["refund"]["action"], "refund_already_requested");
    assert_eq!(v["data"]["refund"]["executable_at"], NOW);
    assert_eq!(v["data"]["refund"]["seconds_left"], 0);
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn cancel_with_the_refund_already_requested_needs_no_wallet() {
    let server = MockServer::start().await;
    mount_cancel(&server).await;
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
    let v = val(&cancel(&server, None, false).await.expect("cancel ok"));
    assert_eq!(v["data"]["refund"]["action"], "refund_already_requested");
    assert_eq!(v["data"]["refund"]["seconds_left"], DELAY - 100);
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn cancel_with_an_out_of_range_receipt_timeout_is_refused_before_the_cancel() {
    let server = MockServer::start().await;
    let mut args = cancel_args(None);
    args.receipt_timeout = Some(std::time::Duration::MAX);
    let err = task::run(&ctx_for(&server), task::Command::Cancel(args))
        .await
        .unwrap_err();
    assert!(matches!(err, CmdError::Usage(_)), "{err:?}");
    assert_eq!(posts_to(&server, "/cancel").await, 0);
}

#[tokio::test]
async fn cancel_without_a_wallet_exits_10_and_names_the_retry() {
    let server = MockServer::start().await;
    mount_cancel(&server).await;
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
    let err = cancel(&server, None, false).await.unwrap_err();
    assert!(
        matches!(&err, CmdError::CancelledRefundNotRequested { message, .. }
            if message.contains(&format!("taskfast escrow refund {TASK_ID}"))),
        "{err:?}"
    );
    assert_eq!(err.exit_code(), ExitCode::CancelledRefundNotRequested);
    assert_eq!(err.exit_code().as_u8(), 10);
    assert_eq!(posts_to(&server, "/cancel").await, 1);
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn cancel_with_a_wallet_that_is_not_the_poster_exits_10_and_sends_nothing() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_cancel(&server).await;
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
    let err = cancel(&server, Some(&keys), false).await.unwrap_err();
    assert!(
        matches!(&err, CmdError::CancelledRefundNotRequested { message, .. } if message.contains("not_escrow_poster")),
        "{err:?}"
    );
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn cancel_dry_run_makes_no_request() {
    let server = MockServer::start().await;
    let v = val(&cancel(&server, None, true).await.expect("dry-run"));
    assert_eq!(v["data"]["action"], "would_cancel");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn cancel_with_a_request_pending_and_the_timing_read_failing_still_reports_it() {
    let server = MockServer::start().await;
    mount_cancel(&server).await;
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
    node.set_call_revert(sel(refund_requested_at_calldata(escrow_id())));
    let v = val(&cancel(&server, None, false).await.expect("cancel ok"));
    assert_eq!(v["data"]["refund"]["action"], "refund_already_requested");
    assert_eq!(v["data"]["refund"]["executable_at"], Value::Null);
    assert!(v["data"]["refund"]["warning"].is_string());
    assert_eq!(sent(&node), vec![]);
}

async fn cancel_with_ctx_timeout(
    server: &MockServer,
    configured: Option<std::time::Duration>,
    flag: Option<std::time::Duration>,
) -> Result<Envelope, CmdError> {
    let mut ctx = ctx_for(server);
    ctx.receipt_timeout = configured;
    let mut args = cancel_args(None);
    args.receipt_timeout = flag;
    task::run(&ctx, task::Command::Cancel(args)).await
}

#[tokio::test]
async fn cancel_with_an_overflowing_configured_receipt_timeout_is_refused_before_the_cancel() {
    let server = MockServer::start().await;
    let err = cancel_with_ctx_timeout(&server, Some(std::time::Duration::MAX), None)
        .await
        .unwrap_err();
    assert!(matches!(err, CmdError::Usage(_)), "{err:?}");
    assert_eq!(posts_to(&server, "/cancel").await, 0);
}

#[tokio::test]
async fn a_valid_receipt_timeout_flag_wins_over_an_overflowing_configured_one() {
    let server = MockServer::start().await;
    mount_cancel(&server).await;
    mount_api(&server, error_body(409, "refund_not_pending")).await;
    let v = val(&cancel_with_ctx_timeout(
        &server,
        Some(std::time::Duration::MAX),
        Some(std::time::Duration::from_secs(5)),
    )
    .await
    .expect("flag wins"));
    assert_eq!(v["data"]["status"], "cancelled");
    assert_eq!(posts_to(&server, "/cancel").await, 1);
}

#[tokio::test]
async fn cancel_that_loses_the_race_to_another_request_reports_it_and_sends_nothing() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_cancel(&server).await;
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
    node.queue_call_results(
        sel(get_escrow_calldata(escrow_id())),
        [OPEN, PENDING_REFUND]
            .iter()
            .map(|state| {
                let mut raw = addr_word(keys.address);
                for _ in 0..6 {
                    raw.extend(word(0));
                }
                raw.extend(word(u64::from(*state)));
                raw
            })
            .collect(),
    );
    let v = val(&cancel(&server, Some(&keys), false)
        .await
        .expect("cancel ok"));
    assert_eq!(v["data"]["refund"]["action"], "refund_already_requested");
    assert_eq!(v["data"]["refund"]["executable_at"], NOW - 100 + DELAY);
    assert_eq!(sent(&node), vec![]);
}

#[tokio::test]
async fn cancel_that_loses_the_race_and_cannot_read_the_time_still_reports_the_request() {
    let server = MockServer::start().await;
    let keys = fresh_keys();
    mount_cancel(&server).await;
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
    node.queue_call_results(
        sel(get_escrow_calldata(escrow_id())),
        [OPEN, PENDING_REFUND]
            .iter()
            .map(|state| {
                let mut raw = addr_word(keys.address);
                for _ in 0..6 {
                    raw.extend(word(0));
                }
                raw.extend(word(u64::from(*state)));
                raw
            })
            .collect(),
    );
    node.set_call_revert(sel(refund_requested_at_calldata(escrow_id())));
    let v = val(&cancel(&server, Some(&keys), false)
        .await
        .expect("cancel ok"));
    assert_eq!(v["data"]["refund"]["action"], "refund_already_requested");
    assert_eq!(v["data"]["refund"]["executable_at"], Value::Null);
    assert!(v["data"]["refund"]["warning"].is_string());
    assert_eq!(sent(&node), vec![]);
}
