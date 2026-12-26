// SPDX-License-Identifier: MIT
//! End-to-end tests for `taskfast cast` (gh#101).
//!
//! `cast` needs no TaskFast API at all when `--rpc-url` is given: the override
//! path talks straight to the RPC endpoint, here the in-memory
//! [`MockTempoRpc`] registered under a fresh URL.

mod common;

use common::stalled_502;
use std::path::PathBuf;
use std::sync::Arc;

use alloy_primitives::{keccak256, Address};
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};

use wiremock::MockServer;

use taskfast_cli::tempo_session::{register_mock_rpc, MockTempoRpc};

use taskfast_cli::cmd::cast::{run, CallArgs, Command, RpcArgs, SendArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::{Envelope, Environment};

const TARGET: &str = "0x31de2fd7d1d4bfcfb3d2b4bfc30f6b46f2b55db2";
const HOLDER: &str = "0x00000000000000000000000000000000000000aa";

fn ctx(dry_run: bool) -> Ctx {
    Ctx {
        environment: Environment::Local,
        config_path: PathBuf::from("/dev/null"),
        dry_run,
        quiet: true,
        allow_custom_endpoints: true,
        ..Default::default()
    }
}

fn envelope_value(env: &Envelope) -> Value {
    serde_json::to_value(env).expect("serialize envelope")
}

/// A fresh `--rpc-url` served by an in-memory testnet node.
fn node() -> (String, Arc<MockTempoRpc>) {
    let url = format!("http://node-{}/", uuid::Uuid::new_v4().simple());
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(42431);
    register_mock_rpc(&url, node.clone());
    (url, node)
}

/// ABI selector of a Solidity signature.
fn selector(sig: &str) -> [u8; 4] {
    keccak256(sig.as_bytes())[..4].try_into().unwrap()
}

struct Keys {
    _tmp: tempfile::TempDir,
    keystore_path: PathBuf,
    password_path: PathBuf,
}

fn fresh_keys() -> Keys {
    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").expect("write password");
    Keys {
        _tmp: tmp,
        keystore_path,
        password_path,
    }
}

fn send_args(keys: &Keys, rpc_url: String) -> SendArgs {
    SendArgs {
        to: TARGET.into(),
        sig: "approve(address,uint256)".into(),
        args: vec![HOLDER.into(), "5000000".into()],
        keystore: Some(keys.keystore_path.display().to_string()),
        wallet_password_file: Some(keys.password_path.clone()),
        wallet_address: None,
        rpc_url: Some(rpc_url),
        receipt_timeout: None,
    }
}

// ---------------------------------------------------------------- call

#[tokio::test]
async fn call_decodes_declared_outputs() {
    let (url, node) = node();
    // bool true, ABI-encoded: 32 bytes ending in 0x01.
    let word = format!("0x{}{}", "00".repeat(31), "01");
    node.set_call_result(selector("paused()"), hex::decode(&word[2..]).unwrap());

    let env = run(
        &ctx(false),
        Command::Call(CallArgs {
            to: TARGET.into(),
            sig: "paused()(bool)".into(),
            args: vec![],
            rpc_url: Some(url),
        }),
    )
    .await
    .expect("call succeeds");

    let v = envelope_value(&env);
    assert_eq!(v["data"]["decoded"], json!([true]));
    assert_eq!(v["data"]["raw"], json!(word));
    // gh#459: the node is checked first, so one eth_chainId then one eth_call.
    assert_eq!(node.request_count(), 2, "eth_chainId then eth_call");
}

#[tokio::test]
async fn call_without_declared_outputs_returns_raw_only() {
    let (url, node) = node();
    let word = format!("0x{}{}", "00".repeat(31), "01");
    node.set_call_result(selector("paused()"), hex::decode(&word[2..]).unwrap());

    let env = run(
        &ctx(false),
        Command::Call(CallArgs {
            to: TARGET.into(),
            sig: "paused()".into(),
            args: vec![],
            rpc_url: Some(url),
        }),
    )
    .await
    .expect("call succeeds");

    let v = envelope_value(&env);
    assert_eq!(v["data"]["decoded"], Value::Null);
    assert_eq!(v["data"]["raw"], json!(word));
}

#[tokio::test]
async fn call_rejects_invalid_address() {
    let err = run(
        &ctx(false),
        Command::Call(CallArgs {
            to: "not-an-address".into(),
            sig: "paused()(bool)".into(),
            args: vec![],
            rpc_url: Some("http://rpc.invalid".into()),
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn call_rejects_arity_mismatch_before_network() {
    // No mock server at all — the arity check must fire before any I/O.
    let err = run(
        &ctx(false),
        Command::Call(CallArgs {
            to: TARGET.into(),
            sig: "balanceOf(address)(uint256)".into(),
            args: vec![],
            rpc_url: Some("http://rpc.invalid".into()),
        }),
    )
    .await
    .unwrap_err();
    match err {
        CmdError::Usage(m) => assert!(m.contains("takes 1"), "msg: {m}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn custom_rpc_url_requires_allow_flag() {
    let mut c = ctx(false);
    c.allow_custom_endpoints = false;
    let err = run(
        &c,
        Command::Call(CallArgs {
            to: TARGET.into(),
            sig: "paused()(bool)".into(),
            args: vec![],
            rpc_url: Some("http://192.0.2.1:8545".into()),
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

// ---------------------------------------------------------------- send

/// gh#459: a `send --dry-run` is the same transaction as the live one, just
/// not broadcast — so it checks the node and opens the wallet first.
#[tokio::test]
async fn send_dry_run_builds_calldata_after_the_node_check() {
    let (url, node) = node();
    let keys = fresh_keys();
    let env = run(&ctx(true), Command::Send(send_args(&keys, url)))
        .await
        .expect("dry-run succeeds");

    let v = envelope_value(&env);
    assert_eq!(v["data"]["action"], json!("would_send"));
    let calldata = v["data"]["calldata"].as_str().expect("calldata string");
    // IERC20.approve selector.
    assert!(calldata.starts_with("0x095ea7b3"), "calldata: {calldata}");
    // selector + 2 words, hex-encoded with 0x prefix.
    assert_eq!(calldata.len(), 2 + 2 * (4 + 64));
    assert_eq!(node.request_count(), 1, "one eth_chainId, nothing else");
    assert!(node.sent_transactions().is_empty(), "nothing was broadcast");
}

#[tokio::test]
async fn send_broadcasts_and_reports_tx_hash() {
    let (url, node) = node();

    let keys = fresh_keys();
    let env = run(&ctx(false), Command::Send(send_args(&keys, url)))
        .await
        .expect("send succeeds");

    // The live leg: chain id checked, one tx to the target signed for that
    // chain, and its hash reported.
    let sent = node.sent_transactions();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, TARGET.parse::<Address>().unwrap());
    assert!(sent[0].1.starts_with(&selector("approve(address,uint256)")));
    assert_eq!(node.broadcast_chain_ids(), [Some(42431)]);
    let v = envelope_value(&env);
    assert_eq!(v["data"]["action"], json!("sent"));
    assert_eq!(
        v["data"]["tx_hash"],
        json!(format!("{:#x}", node.tx_hashes()[0]))
    );
}

#[tokio::test]
async fn send_dry_run_still_enforces_endpoint_guard() {
    // Dry-run must reject the same override URLs live mode would
    // (validate_override_rpc_url is pure, so no network is touched).
    let keys = fresh_keys();
    let mut c = ctx(true);
    c.allow_custom_endpoints = false;
    let err = run(
        &c,
        Command::Send(send_args(&keys, "http://192.0.2.1:8545".into())),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn send_rejects_wallet_address_mismatch() {
    let (url, _node) = node();
    let keys = fresh_keys();
    let mut args = send_args(&keys, url);
    args.wallet_address = Some(HOLDER.into()); // random keystore ≠ fixed addr
    let err = run(&ctx(true), Command::Send(args)).await.unwrap_err();
    match err {
        CmdError::Usage(m) => assert!(m.contains("does not match"), "msg: {m}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

// ---------------------------------------------------------------- rpc

#[tokio::test]
async fn rpc_passes_through_method_params_and_result() {
    let (url, node) = node();
    node.set_raw("tempo_fundAddress", json!({"funded": true}));

    let env = run(
        &ctx(false),
        Command::Rpc(RpcArgs {
            method: "tempo_fundAddress".into(),
            params: Some(format!("[\"{HOLDER}\"]")),
            rpc_url: Some(url),
        }),
    )
    .await
    .expect("rpc succeeds");

    let v = envelope_value(&env);
    assert_eq!(v["data"]["result"], json!({"funded": true}));
    assert_eq!(
        node.raw_calls(),
        [("tempo_fundAddress".to_string(), json!([HOLDER]))]
    );
}

#[tokio::test]
async fn rpc_dry_run_short_circuits() {
    // A raw passthrough can't distinguish reads from mutations, so dry-run
    // must not touch the network at all (rpc.invalid would fail if it did).
    let env = run(
        &ctx(true),
        Command::Rpc(RpcArgs {
            method: "eth_sendRawTransaction".into(),
            params: Some("[\"0xdead\"]".into()),
            rpc_url: Some("http://rpc.invalid".into()),
        }),
    )
    .await
    .expect("dry-run succeeds");

    let v = envelope_value(&env);
    assert_eq!(v["data"]["action"], json!("would_rpc"));
    assert_eq!(v["data"]["params"], json!(["0xdead"]));
}

#[tokio::test]
async fn rpc_dry_run_still_enforces_endpoint_guard() {
    let mut c = ctx(true);
    c.allow_custom_endpoints = false;
    let err = run(
        &c,
        Command::Rpc(RpcArgs {
            method: "eth_chainId".into(),
            params: None,
            rpc_url: Some("http://192.0.2.1:8545".into()),
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn rpc_rejects_malformed_params_json() {
    let err = run(
        &ctx(false),
        Command::Rpc(RpcArgs {
            method: "eth_chainId".into(),
            params: Some("not json".into()),
            rpc_url: Some("http://rpc.invalid".into()),
        }),
    )
    .await
    .unwrap_err();
    match err {
        CmdError::Usage(m) => assert!(m.contains("not valid JSON"), "msg: {m}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

// ------------------------------------------------- explicit node, no API key

/// C8/R12 (gh#459): checking the node first must not start charging `cast` a
/// TaskFast API key when the node is not the deployment's. `call`, `rpc` and
/// `send --dry-run` all work with no key and with one, the first thing each
/// asks the node is `eth_chainId`, the key never leaves the host, and the
/// TaskFast API is not contacted at all.
#[tokio::test]
async fn an_explicit_rpc_url_needs_no_api_key_and_never_receives_one() {
    let word = format!("\"0x{}01\"", "00".repeat(31));
    for api_key in [None, Some("secret-api-key")] {
        for verb in ["call", "rpc", "send"] {
            let case = format!("{verb} api_key={}", api_key.is_some());
            // No mocks mounted: a request to the API base is a failure.
            let api = MockServer::start().await;
            let (url, asked) = common::json_rpc_node(vec![
                ("eth_chainId", "\"0xa5bf\"".to_string()),
                ("eth_call", word.clone()),
                ("tempo_fundAddress", r#"{"funded": true}"#.to_string()),
            ]);
            let keys = fresh_keys();
            let c = Ctx {
                api_key: api_key.map(String::from),
                api_base: Some(api.uri()),
                dry_run: verb == "send",
                ..ctx(false)
            };

            let cmd = match verb {
                "call" => Command::Call(CallArgs {
                    to: TARGET.into(),
                    sig: "paused()(bool)".into(),
                    args: vec![],
                    rpc_url: Some(url),
                }),
                "rpc" => Command::Rpc(RpcArgs {
                    method: "tempo_fundAddress".into(),
                    params: Some(format!("[\"{HOLDER}\"]")),
                    rpc_url: Some(url),
                }),
                _ => Command::Send(send_args(&keys, url)),
            };
            run(&c, cmd)
                .await
                .unwrap_or_else(|e| panic!("{case}: {e:?}"));

            let asked = asked.lock().unwrap().clone();
            assert_eq!(asked[0].0, "eth_chainId", "{case}: {asked:?}");
            assert!(
                asked.iter().all(|(_, key)| key.is_none()),
                "{case}: the API key reached the node: {asked:?}"
            );
            assert!(
                api.received_requests().await.expect("recording").is_empty(),
                "{case}: the TaskFast API was contacted"
            );
        }
    }
}

#[tokio::test]
async fn rpc_http_errors_report_the_status_without_waiting_for_the_body() {
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        run(
            &ctx(false),
            Command::Call(CallArgs {
                to: TARGET.into(),
                sig: "paused()(bool)".into(),
                args: vec![],
                rpc_url: Some(stalled_502()),
            }),
        ),
    )
    .await
    .expect("cast waited for the error body")
    .expect_err("502 is an error");

    let msg = err.to_string();
    assert!(msg.contains("502"), "{msg}");
    assert!(!msg.contains("dummy-route-token"), "{msg}");
}
