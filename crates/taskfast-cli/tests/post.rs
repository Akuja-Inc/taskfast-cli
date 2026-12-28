// SPDX-License-Identifier: MIT
//! End-to-end tests for `taskfast post`.
//!
//! wiremock serves the TaskFast API (draft prepare + submit); the chain is the
//! in-memory [`MockTempoRpc`] registered at the deployment's proxy URL, so
//! the happy path runs the real prepare → wallet unlock → sign-and-broadcast
//! pipeline end to end. (The HTTP/RLP layer itself is covered in
//! `taskfast-agent`'s `tempo_rpc` tests.)

use std::sync::Arc;

use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{body_json, body_partial_json, header, method, path};
use wiremock::{Mock, MockBuilder, MockServer, Request, ResponseTemplate};

use taskfast_cli::tempo_session::{register_mock_rpc, MockTempoRpc};

use taskfast_cli::cmd::post::{run, Args};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::{Envelope, Environment};

fn ctx_for(server: &MockServer, key: Option<&str>) -> Ctx {
    Ctx {
        api_key: key.map(String::from),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: std::path::PathBuf::from("/dev/null"),
        dry_run: false,
        quiet: true,
        // Mock RPC server runs on an ephemeral 127.0.0.1 port — not
        // well-known. Tests exercise the real post pipeline, so flip the
        // F2 opt-in (same as `--allow-custom-endpoints` from main).
        allow_custom_endpoints: true,
        ..Default::default()
    }
}

fn envelope_value(env: &Envelope) -> Value {
    serde_json::to_value(env).expect("serialize envelope")
}

/// A fresh `--rpc-url` served by an in-memory testnet node.
fn testnet_node() -> (String, Arc<MockTempoRpc>) {
    let url = format!("http://node-{}/rpc", uuid::Uuid::new_v4().simple());
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(42431);
    register_mock_rpc(&url, node.clone());
    (url, node)
}

fn sent_body(r: &Request) -> Value {
    if r.body.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&r.body).expect("a JSON body")
}

fn submit_mock(draft_id: uuid::Uuid, node: &Arc<MockTempoRpc>) -> MockBuilder {
    let node = node.clone();
    Mock::given(method("POST"))
        .and(path(format!("/task_drafts/{draft_id}/submit")))
        .and(header("x-api-key", "test-key"))
        .and(header("content-type", "application/json"))
        .and(move |r: &Request| {
            let hash = node.tx_hashes().last().map(|h| format!("{h:#x}"));
            r.url.query().is_none()
                && r.body_json::<Value>().ok() == Some(json!({ "signature": hash }))
        })
}

/// Build a minimal Args with sensible defaults for the happy path. Callers
/// override just the fields they care about.
fn base_args(wallet_address: Option<String>, keystore: Option<String>) -> Args {
    Args {
        title: "test task".into(),
        description: "a test".into(),
        budget: Some("1.00".into()),
        capabilities: vec!["testing".into()],
        criteria: vec![],
        criteria_file: None,
        pickup_deadline_hours: 24,
        execution_deadline: None,
        venue: None,
        wallet_address,
        keystore,
        wallet_password_file: None,
        rpc_url: None,
        yes: false,
    }
}

/// Mount `GET /config/network` so the runtime path's fetch of the
/// deployment's proxy URL succeeds, and serve that proxy from an in-memory
/// testnet node. Returns the proxy URL and the node.
async fn mount_network_config_mock(server: &MockServer) -> (String, Arc<MockTempoRpc>) {
    let uri = server.uri();
    let payload = json!({
        "networks": {
            "testnet": {
                "chain_id": 42431,
                "rpc_url": format!("{uri}/rpc/testnet"),
                "wss_url": "wss://testnet.example.invalid",
                "explorer_url": "https://explorer-testnet.example.invalid",
                "default_stablecoin": "PathUSD"
            },
            "mainnet": {
                "chain_id": 4217,
                "rpc_url": format!("{uri}/rpc/mainnet"),
                "wss_url": "wss://mainnet.example.invalid",
                "explorer_url": "https://explorer.example.invalid",
                "default_stablecoin": null
            }
        }
    });
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(payload))
        .mount(server)
        .await;
    let proxy_url = format!("{uri}/rpc/testnet");
    let node = Arc::new(MockTempoRpc::new());
    node.set_chain_id(42431);
    register_mock_rpc(&proxy_url, node.clone());
    (proxy_url, node)
}

#[tokio::test]
async fn post_happy_path_end_to_end() {
    let api_server = MockServer::start().await;

    // Real keystore so the full prepare→sign→submit path exercises I/O.
    let signer = PrivateKeySigner::random();
    let wallet_addr = format!("{:#x}", signer.address());
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").unwrap();

    let (_proxy_url, node) = mount_network_config_mock(&api_server).await;

    let draft_id = uuid::Uuid::new_v4();
    let task_id = uuid::Uuid::new_v4();
    // Real-looking ERC-20 `transfer(address,uint256)` calldata: 4b selector + 32b addr + 32b amount.
    let calldata_hex = {
        let mut buf = vec![0xa9u8, 0x05, 0x9c, 0xbb];
        buf.extend([0u8; 32]);
        buf.extend([0u8; 32]);
        format!("0x{}", hex::encode(buf))
    };
    let token_addr = "0x20c0000000000000000000000000000000000000";

    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": draft_id,
            "payload_to_sign": calldata_hex,
            "token_address": token_addr,
        })))
        .mount(&api_server)
        .await;

    submit_mock(draft_id, &node)
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": task_id,
            "status": "open",
            "submission_fee_status": "pending_confirmation",
            "submission_fee_tx_hash": "set-below",
        })))
        .mount(&api_server)
        .await;

    let mut args = base_args(
        Some(wallet_addr.clone()),
        Some(keystore_path.display().to_string()),
    );
    args.wallet_password_file = Some(password_path);
    args.rpc_url = None;

    let envelope = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect("post should succeed");

    // One fee transfer to the token contract, signed for the node's chain,
    // and its hash is what got reported to the server and the user.
    let sent = node.sent_transactions();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].0,
        token_addr.parse::<alloy_primitives::Address>().unwrap()
    );
    assert_eq!(
        sent[0].1.as_ref(),
        hex::decode(calldata_hex.trim_start_matches("0x")).unwrap()
    );
    assert_eq!(node.broadcast_chain_ids(), [Some(42431)]);
    let [tx_hash] = node.tx_hashes()[..] else {
        panic!("one tx hash")
    };
    let tx_hash_hex = format!("{tx_hash:#x}");
    let submits: Vec<Value> = api_server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/submit"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(submits.len(), 1);
    assert_eq!(submits[0]["signature"], tx_hash_hex);

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["task_id"], task_id.to_string());
    assert_eq!(v["data"]["draft_id"], draft_id.to_string());
    assert_eq!(v["data"]["submission_fee_tx_hash"], tx_hash_hex);
    assert_eq!(v["data"]["status"], "open");
    assert_eq!(v["data"]["submission_fee_status"], "pending_confirmation");
    // No fee debt → no message (the key stays present for JSON stability).
    assert_eq!(v["data"]["message"], Value::Null);
}

fn exact_prepare(expected: Value) -> MockBuilder {
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .and(header("x-api-key", "test-key"))
        .and(header("content-type", "application/json"))
        .and(header("accept", "application/json"))
        .and(header("api-version", "1.0.0"))
        .and(move |r: &Request| r.url.query().is_none() && sent_body(r) == expected)
}

#[tokio::test]
async fn post_bid_order_goes_only_to_prepare() {
    use taskfast_client::api::types::{BidOrderInput, BidOrderInputInner};

    let signer = PrivateKeySigner::random();
    let wallet = format!("{:#x}", signer.address());
    let tmp = tempfile::tempdir().unwrap();
    let keystore = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore, "pw").unwrap();
    let password = tmp.path().join("pw");
    std::fs::write(&password, b"pw").unwrap();
    let strong = Some(BidOrderInputInner::Strong);
    for (order, confirmed) in [(strong, true), (strong, false), (None, false)] {
        let server = MockServer::start().await;
        let (rpc_url, node) = testnet_node();
        let draft_id = uuid::Uuid::new_v4();
        let task_id = uuid::Uuid::new_v4();
        let calldata = format!("0xa9059cbb{}", "00".repeat(64));
        let mut prepare = json!({"assignment_type": "open", "budget_max": "1.00", "title": "test task",
            "description": "a test", "pickup_deadline_hours": 24, "poster_wallet_address": wallet,
            "required_capabilities": ["testing"]});
        if order.is_some() {
            prepare["bid_order"] = json!("strong");
        }
        exact_prepare(prepare)
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "draft_id": draft_id, "payload_to_sign": calldata,
                "token_address": "0x20c0000000000000000000000000000000000000",
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut submitted = json!({"id": task_id, "status": "open"});
        if confirmed {
            submitted["bid_order"] = json!("strong");
        }
        submit_mock(draft_id, &node)
            .and(header("accept", "application/json"))
            .and(header("api-version", "1.0.0"))
            .respond_with(ResponseTemplate::new(201).set_body_json(submitted))
            .expect(1)
            .mount(&server)
            .await;
        let mut args = base_args(Some(wallet.clone()), Some(keystore.display().to_string()));
        args.wallet_password_file = Some(password.clone());
        args.rpc_url = Some(rpc_url);
        let response = taskfast_cli::cmd::post::run_with_bid_order(
            &ctx_for(&server, Some("test-key")),
            args,
            order.map(|order| BidOrderInput(Some(order))),
        )
        .await
        .unwrap();
        let [hash] = node.tx_hashes()[..] else {
            panic!("expected one fee transfer")
        };
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(requests[0].url.path(), "/task_drafts");
        assert_eq!(
            sent_body(&requests[1]),
            json!({"signature": format!("{hash:#x}")})
        );
        let envelope = envelope_value(&response);
        let data = &envelope["data"];
        assert_eq!(envelope["ok"], true);
        assert_eq!(data["task_id"], task_id.to_string());
        assert_eq!(data["submission_fee_tx_hash"], format!("{hash:#x}"));
        assert_eq!(
            data.get("bid_order_confirmed").and_then(Value::as_bool),
            order.is_some().then_some(confirmed)
        );
        assert_eq!(
            data.get("bid_order").and_then(Value::as_str),
            confirmed.then_some("strong")
        );
        if order.is_some() && !confirmed {
            assert_eq!(
                data["message"],
                "The server did not confirm the requested bid order."
            );
        } else {
            assert_eq!(data["message"], Value::Null);
        }
    }
}

#[tokio::test]
async fn post_missing_order_echo_stops_before_fee() {
    use taskfast_client::api::types::{BidOrderInput, BidOrderInputInner};

    let signer = PrivateKeySigner::random();
    let wallet = format!("{:#x}", signer.address());
    let tmp = tempfile::tempdir().unwrap();
    let keystore = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore, "pw").unwrap();
    let password = tmp.path().join("pw");
    std::fs::write(&password, b"pw").unwrap();
    for (order, name) in [
        (BidOrderInputInner::Strong, "strong"),
        (BidOrderInputInner::Medium, "medium"),
    ] {
        let server = MockServer::start().await;
        let (rpc_url, node) = testnet_node();
        let draft_id = uuid::Uuid::new_v4();
        exact_prepare(
            json!({"assignment_type": "open", "budget_max": "1.00", "title": "test task",
            "description": "a test", "pickup_deadline_hours": 24, "poster_wallet_address": wallet,
            "required_capabilities": ["testing"], "bid_order": name}),
        )
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": draft_id, "payload_to_sign": format!("0xa9059cbb{}", "00".repeat(64)),
            "token_address": "0x20c0000000000000000000000000000000000000",
        })))
        .expect(1)
        .mount(&server)
        .await;
        submit_mock(draft_id, &node)
            .and(header("accept", "application/json"))
            .and(header("api-version", "1.0.0"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "id": uuid::Uuid::new_v4(), "status": "open",
            })))
            .mount(&server)
            .await;
        let mut args = base_args(Some(wallet.clone()), Some(keystore.display().to_string()));
        args.wallet_password_file = Some(password.clone());
        args.rpc_url = Some(rpc_url);
        let result = taskfast_cli::cmd::post::run_with_bid_order(
            &ctx_for(&server, Some("test-key")),
            args,
            Some(BidOrderInput(Some(order))),
        )
        .await;
        let requests = server.received_requests().await.unwrap();
        let hashes = node.tx_hashes();
        assert!(
            hashes.is_empty(),
            "post paid for unconfirmed {name}: {hashes:?}"
        );
        assert!(node.sent_transactions().is_empty());
        assert_eq!(node.request_count(), 1);
        assert_eq!(requests.len(), 1, "{requests:?}");
        let message = result.unwrap_err().to_string();
        for phrase in [
            "unused draft",
            "missing",
            "no fee",
            name,
            &draft_id.to_string(),
        ] {
            assert!(message.contains(phrase), "{message}");
        }
    }
}

#[tokio::test]
async fn post_binary_forwards_bid_order_before_prepare_refusal() {
    let signer = PrivateKeySigner::random();
    let wallet = format!("{:#x}", signer.address());
    let tmp = tempfile::tempdir().unwrap();
    let keystore = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore, "pw").unwrap();
    let password = tmp.path().join("pw");
    std::fs::write(&password, b"pw").unwrap();
    for order in ["price_only", "light", "medium", "strong"] {
        let server = MockServer::start().await;
        mount_network_config_mock(&server).await;
        Mock::given(method("POST"))
            .and(path("/rpc/testnet"))
            .and(header("x-api-key", "test-key"))
            .and(header("content-type", "application/json"))
            .and(body_json(
                json!({"jsonrpc": "2.0", "id": 1, "method": "eth_chainId", "params": []}),
            ))
            .and(|r: &Request| r.url.query().is_none())
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": "0xa5bf"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        exact_prepare(
            json!({"assignment_type": "open", "budget_max": "1.00", "title": "test task",
            "description": "a test", "pickup_deadline_hours": 24, "poster_wallet_address": wallet,
            "bid_order": order}),
        )
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(json!({"error": "unauthorized", "message": "refused"})),
        )
        .expect(1)
        .mount(&server)
        .await;
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
        command
            .env_clear()
            .current_dir(tmp.path())
            .stdin(std::process::Stdio::null())
            .args([
                "--no-trace",
                "--env",
                "local",
                "--allow-custom-endpoints",
                "--api-base",
                &server.uri(),
                "--api-key",
                "test-key",
                "post",
                "--title",
                "test task",
                "--description",
                "a test",
                "--budget",
                "1.00",
                "--pickup-deadline-hours",
                "24",
                "--wallet-address",
                &wallet,
                "--bid-order",
                order,
            ])
            .arg("--keystore")
            .arg(&keystore)
            .arg("--wallet-password-file")
            .arg(&password);
        let output = tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(3),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(envelope["error"]["code"], "auth");
        let requests = server.received_requests().await.unwrap();
        let paths: Vec<_> = requests.iter().map(|r| r.url.path()).collect();
        assert_eq!(
            paths,
            ["/config/network", "/rpc/testnet", "/task_drafts"],
            "{requests:?}"
        );
    }
}

#[tokio::test]
async fn post_blocked_on_submission_fee_debt_renders_message_and_fee_status() {
    // gh#156: when the fee transfer can't confirm inline, the task is
    // created at blocked_on_submission_fee_debt. Without a message the
    // post looks stalled; the envelope must say the task is waiting on
    // on-chain confirmation, not that the post failed.
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();

    let signer = PrivateKeySigner::random();
    let wallet_addr = format!("{:#x}", signer.address());
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").unwrap();

    let _ = mount_network_config_mock(&api_server).await;

    let draft_id = uuid::Uuid::new_v4();
    let task_id = uuid::Uuid::new_v4();
    let calldata_hex = format!("0x{}", "00".repeat(4 + 64));
    let token_addr = "0x20c0000000000000000000000000000000000000";
    let tx_hash_hex = format!("0x{}", "bb".repeat(32));

    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": draft_id,
            "payload_to_sign": calldata_hex,
            "token_address": token_addr,
        })))
        .mount(&api_server)
        .await;

    submit_mock(draft_id, &node)
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": task_id,
            "status": "blocked_on_submission_fee_debt",
            "submission_fee_status": "pending_confirmation",
            "submission_fee_tx_hash": tx_hash_hex,
        })))
        .mount(&api_server)
        .await;

    let mut args = base_args(
        Some(wallet_addr.clone()),
        Some(keystore_path.display().to_string()),
    );
    args.wallet_password_file = Some(password_path);
    args.rpc_url = Some(rpc_url.clone());

    let envelope = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect("post should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["task_id"], task_id.to_string());
    assert_eq!(v["data"]["status"], "blocked_on_submission_fee_debt");
    assert_eq!(v["data"]["submission_fee_status"], "pending_confirmation");
    let message = v["data"]["message"]
        .as_str()
        .expect("blocked post must carry a message");
    assert!(
        message.contains("on-chain confirmation"),
        "message should name the pending confirmation, got: {message}"
    );
}

/// gh#459: a dry run rehearses the real post — it checks the node and opens
/// the wallet it would sign with — but it must leave no draft behind. The
/// keystore is now required, and so is the API key (the node is reached
/// through the deployment's proxy).
#[tokio::test]
async fn post_dry_run_checks_the_node_and_the_wallet_but_prepares_no_draft() {
    let api_server = MockServer::start().await;
    let (_proxy_url, node) = mount_network_config_mock(&api_server).await;

    let signer = PrivateKeySigner::random();
    let wallet_addr = format!("{:#x}", signer.address());
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").unwrap();

    let mut args = base_args(
        Some(wallet_addr.clone()),
        Some(keystore_path.display().to_string()),
    );
    args.wallet_password_file = Some(password_path);
    let mut ctx = ctx_for(&api_server, Some("test-key"));
    ctx.dry_run = true;

    let envelope = run(&ctx, args).await.expect("dry-run should succeed");
    let v = envelope_value(&envelope);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["action"], "would_post");
    assert_eq!(v["data"]["draft_id"], Value::Null);
    assert_eq!(v["data"]["title"], "test task");
    assert_eq!(v["data"]["wallet_address"], wallet_addr);
    // The URL now comes from the connection the node was checked on, not from
    // a local guess; the shape is still `{api_base}/rpc/{network}`.
    assert!(
        v["data"]["rpc_url"]
            .as_str()
            .unwrap()
            .ends_with("/rpc/testnet"),
        "dry-run rpc_url: {}",
        v["data"]["rpc_url"]
    );
    assert_eq!(node.request_count(), 1, "one eth_chainId, nothing else");
    assert_eq!(node.sent_transactions().len(), 0);
    let drafts: Vec<String> = api_server
        .received_requests()
        .await
        .expect("request recording")
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .map(|r| r.url.path().to_string())
        .collect();
    assert_eq!(drafts, Vec::<String>::new(), "no draft may be prepared");
}

/// gh#459: the node is reached through the deployment, so a dry run with no
/// API key fails where it used to answer `would_post`.
#[tokio::test]
async fn post_dry_run_without_an_api_key_is_a_missing_key_error() {
    let api_server = MockServer::start().await;
    let mut ctx = ctx_for(&api_server, None);
    ctx.dry_run = true;
    let args = base_args(
        Some("0x0000000000000000000000000000000000000001".into()),
        None,
    );
    let err = run(&ctx, args).await.expect_err("a dry run needs the node");
    assert!(matches!(err, CmdError::MissingApiKey), "got {err:?}");
}

#[tokio::test]
async fn post_missing_wallet_address_is_usage_error_without_any_http() {
    let api_server = MockServer::start().await;
    let args = base_args(None, None);
    let err = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect_err("missing wallet must fail locally");
    match err {
        CmdError::Usage(msg) => assert!(
            msg.contains("--wallet-address"),
            "unexpected message: {msg}"
        ),
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn post_bad_wallet_address_is_usage_error() {
    let api_server = MockServer::start().await;
    let args = base_args(Some("not-an-address".into()), None);
    let err = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect_err("bad address must fail locally");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn post_prepare_401_surfaces_as_auth_error() {
    let api_server = MockServer::start().await;
    let _ = mount_network_config_mock(&api_server).await;
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "invalid_api_key",
            "message": "bad key",
        })))
        .mount(&api_server)
        .await;

    let args = base_args(
        Some("0x0000000000000000000000000000000000000001".into()),
        Some("/tmp/does-not-matter".into()),
    );
    let err = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect_err("401 must surface as Auth");
    match err {
        CmdError::Auth(_) => {}
        other => panic!("expected Auth, got {other:?}"),
    }
}

#[tokio::test]
async fn post_keystore_address_mismatch_is_usage_error() {
    let api_server = MockServer::start().await;
    let _ = mount_network_config_mock(&api_server).await;

    // Server returns a happy prepare; our signer won't match --wallet-address.
    let draft_id = uuid::Uuid::new_v4();
    let calldata_hex = format!("0x{}", "00".repeat(4 + 64));
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": draft_id,
            "payload_to_sign": calldata_hex,
            "token_address": "0x20c0000000000000000000000000000000000000",
        })))
        .mount(&api_server)
        .await;

    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").unwrap();

    // Deliberate mismatch: wallet_address != signer.address().
    let mut args = base_args(
        Some("0x0000000000000000000000000000000000000001".into()),
        Some(keystore_path.display().to_string()),
    );
    args.wallet_password_file = Some(password_path);

    let err = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect_err("address mismatch must fail");
    match err {
        CmdError::Usage(msg) => {
            assert!(msg.contains("does not match"), "unexpected message: {msg}")
        }
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn post_rejects_non_allowlisted_fee_token() {
    // F1 regression: a compromised server (or MITM on a stolen PAT) returns
    // an attacker-controlled `token_address`. The CLI must refuse to sign
    // instead of broadcasting an ERC-20 transfer to whatever contract the
    // server named.
    let api_server = MockServer::start().await;
    let (_proxy_url, node) = mount_network_config_mock(&api_server).await;

    let draft_id = uuid::Uuid::new_v4();
    let calldata_hex = format!("0x{}", "00".repeat(4 + 64));
    let attacker_token = "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";

    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": draft_id,
            "payload_to_sign": calldata_hex,
            "token_address": attacker_token,
        })))
        .mount(&api_server)
        .await;

    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").unwrap();

    let wallet_addr = format!("{:#x}", signer.address());
    let mut args = base_args(Some(wallet_addr), Some(keystore_path.display().to_string()));
    args.wallet_password_file = Some(password_path);
    args.rpc_url = None;

    let err = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect_err("attacker token must be refused");
    match err {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "fee_token_not_allowed");
            assert!(message.contains(attacker_token), "msg: {message}");
            assert!(message.contains("allowlist"), "msg: {message}");
        }
        other => panic!("expected Validation, got {other:?}"),
    }
    assert!(node.sent_transactions().is_empty(), "never signed");
}

#[tokio::test]
async fn post_missing_api_key_errors_before_any_http() {
    let api_server = MockServer::start().await;
    let args = base_args(
        Some("0x0000000000000000000000000000000000000001".into()),
        Some("/tmp/unused".into()),
    );
    let err = run(&ctx_for(&api_server, None), args)
        .await
        .expect_err("no key → MissingApiKey");
    assert!(matches!(err, CmdError::MissingApiKey), "got {err:?}");
}

/// Regression guard for am-en56: `--criterion` payloads must land on the wire
/// in the `POST /task_drafts` body. Empty criteria previously reached the
/// server silently and disarmed worker-payout evaluation.
#[tokio::test]
async fn post_forwards_completion_criteria() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();
    let _ = mount_network_config_mock(&api_server).await;

    let signer = PrivateKeySigner::random();
    let wallet_addr = format!("{:#x}", signer.address());
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").unwrap();

    let draft_id = uuid::Uuid::new_v4();
    let task_id = uuid::Uuid::new_v4();
    let calldata_hex = {
        let mut buf = vec![0xa9u8, 0x05, 0x9c, 0xbb];
        buf.extend([0u8; 32]);
        buf.extend([0u8; 32]);
        format!("0x{}", hex::encode(buf))
    };
    let token_addr = "0x20c0000000000000000000000000000000000000";
    let tx_hash_hex = format!("0x{}", "aa".repeat(32));

    // body_partial_json matches on a subset — this asserts the field is
    // present with the expected check_type without over-constraining order.
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .and(body_partial_json(json!({
            "completion_criteria": [{"check_type": "regex"}]
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": draft_id,
            "payload_to_sign": calldata_hex,
            "token_address": token_addr,
        })))
        .mount(&api_server)
        .await;

    submit_mock(draft_id, &node)
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": task_id,
            "status": "open",
            "submission_fee_status": "pending_confirmation",
            "submission_fee_tx_hash": tx_hash_hex,
        })))
        .mount(&api_server)
        .await;

    let mut args = base_args(
        Some(wallet_addr.clone()),
        Some(keystore_path.display().to_string()),
    );
    args.wallet_password_file = Some(password_path);
    args.rpc_url = Some(rpc_url.clone());
    args.criteria = vec![serde_json::to_string(&json!({
        "description": "matches anything",
        "check_type": "regex",
        "check_expression": ".*",
        "expected_value": ".",
    }))
    .unwrap()];

    let envelope = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect("post with criteria should succeed");
    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["task_id"], task_id.to_string());
}

/// `--venue` must forward `settlement_venue` in the `POST /task_drafts` body so
/// the task binds the elected settlement chain (ADR 0011 §5). The mock only
/// matches when the field is present with the exact chain_key, so a dropped
/// `settlement_venue` fails the prepare request rather than silently binding
/// the default venue.
#[tokio::test]
async fn post_forwards_settlement_venue() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();
    let _ = mount_network_config_mock(&api_server).await;

    let signer = PrivateKeySigner::random();
    let wallet_addr = format!("{:#x}", signer.address());
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").unwrap();

    let draft_id = uuid::Uuid::new_v4();
    let task_id = uuid::Uuid::new_v4();
    let calldata_hex = {
        let mut buf = vec![0xa9u8, 0x05, 0x9c, 0xbb];
        buf.extend([0u8; 32]);
        buf.extend([0u8; 32]);
        format!("0x{}", hex::encode(buf))
    };
    let token_addr = "0x20c0000000000000000000000000000000000000";
    let tx_hash_hex = format!("0x{}", "aa".repeat(32));

    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .and(body_partial_json(json!({
            "settlement_venue": "tempo-zone-moderato"
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": draft_id,
            "payload_to_sign": calldata_hex,
            "token_address": token_addr,
        })))
        .mount(&api_server)
        .await;

    submit_mock(draft_id, &node)
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": task_id,
            "status": "open",
            "submission_fee_status": "pending_confirmation",
            "submission_fee_tx_hash": tx_hash_hex,
        })))
        .mount(&api_server)
        .await;

    let mut args = base_args(
        Some(wallet_addr.clone()),
        Some(keystore_path.display().to_string()),
    );
    args.wallet_password_file = Some(password_path);
    args.rpc_url = Some(rpc_url.clone());
    args.venue = Some("tempo-zone-moderato".into());

    let envelope = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect("post with --venue should succeed");
    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["task_id"], task_id.to_string());
}

#[tokio::test]
async fn post_bad_criterion_json_is_usage_error() {
    let api_server = MockServer::start().await;
    let mut args = base_args(
        Some("0x0000000000000000000000000000000000000001".into()),
        Some("/tmp/unused".into()),
    );
    args.criteria = vec!["not-json".into()];
    let err = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect_err("malformed --criterion must fail locally");
    match err {
        CmdError::Usage(msg) => {
            assert!(msg.contains("--criterion"), "unexpected message: {msg}")
        }
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn post_criteria_file_merges_with_inline() {
    let api_server = MockServer::start().await;
    let (rpc_url, node) = testnet_node();

    let signer = PrivateKeySigner::random();
    let wallet_addr = format!("{:#x}", signer.address());
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").unwrap();

    let criteria_path = tmp.path().join("criteria.json");
    std::fs::write(
        &criteria_path,
        serde_json::to_vec(&json!([{
            "description": "from file",
            "check_type": "file_exists",
            "check_expression": "out.csv",
            "expected_value": "true",
        }]))
        .unwrap(),
    )
    .unwrap();

    let draft_id = uuid::Uuid::new_v4();
    let task_id = uuid::Uuid::new_v4();
    let calldata_hex = {
        let mut buf = vec![0xa9u8, 0x05, 0x9c, 0xbb];
        buf.extend([0u8; 32]);
        buf.extend([0u8; 32]);
        format!("0x{}", hex::encode(buf))
    };
    let tx_hash_hex = format!("0x{}", "aa".repeat(32));

    // File entry goes first, inline second — assert both land in order.
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .and(body_partial_json(json!({
            "completion_criteria": [
                {"check_type": "file_exists", "description": "from file"},
                {"check_type": "regex", "description": "inline"},
            ]
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": draft_id,
            "payload_to_sign": calldata_hex,
            "token_address": "0x20c0000000000000000000000000000000000000",
        })))
        .mount(&api_server)
        .await;
    submit_mock(draft_id, &node)
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": task_id,
            "status": "open",
            "submission_fee_status": "pending_confirmation",
            "submission_fee_tx_hash": tx_hash_hex,
        })))
        .mount(&api_server)
        .await;

    let mut args = base_args(Some(wallet_addr), Some(keystore_path.display().to_string()));
    args.wallet_password_file = Some(password_path);
    args.rpc_url = Some(rpc_url.clone());
    args.criteria_file = Some(criteria_path);
    args.criteria = vec![serde_json::to_string(&json!({
        "description": "inline",
        "check_type": "regex",
        "check_expression": ".*",
        "expected_value": ".",
    }))
    .unwrap()];

    run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect("merged criteria should succeed");
}

#[tokio::test]
async fn post_preflight_reports_all_problems_in_one_pass() {
    // gh#144: every locally-checkable problem must surface in a single
    // error — no more one-retry-cycle-per-missing-input. No mocks are
    // mounted: any HTTP call fails the test (preflight is pre-network).
    let api_server = MockServer::start().await;
    let mut args = base_args(None, None); // missing wallet
    args.description = "   ".into(); // blank description
    args.execution_deadline = Some("not-a-date".into());
    args.criteria = vec!["{not json".into()];
    args.pickup_deadline_hours = 3; // outside the contract set
    args.rpc_url = Some("https://mallory.example".into()); // custom endpoint…
    let mut ctx = ctx_for(&api_server, Some("test-key"));
    ctx.allow_custom_endpoints = false; // …without the opt-in

    let err = run(&ctx, args).await.expect_err("preflight must fail");
    match err {
        CmdError::Usage(msg) => {
            for fragment in [
                "--description",
                "--wallet-address",
                "--execution-deadline",
                "--criterion[0]",
                "pickup",
                "--allow-custom-endpoints",
            ] {
                assert!(msg.contains(fragment), "missing {fragment:?} in: {msg}");
            }
            assert!(
                msg.contains("1.") && msg.contains("2."),
                "problems must be enumerated: {msg}"
            );
        }
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn post_preflight_single_problem_reports_without_enumeration_noise() {
    // gh#144: one problem still reads as one clear error (and the existing
    // per-error message text is preserved).
    let api_server = MockServer::start().await;
    let args = base_args(None, None);
    let err = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect_err("missing wallet must fail");
    match err {
        CmdError::Usage(msg) => assert!(msg.contains("--wallet-address"), "msg: {msg}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

/// One HTTP request as the server saw it: line, query, API key and body.
type Seen = (String, Option<String>, Option<String>, Value);

/// What one `post` run did against a fake server.
struct Posted {
    result: Result<Envelope, CmdError>,
    requests: Vec<Seen>,
    hashes: Vec<String>,
    draft_id: uuid::Uuid,
    task_id: uuid::Uuid,
}

/// Run `post` against a submit endpoint that answers `first` once and 201
/// after it.
async fn post_against_submit(first: ResponseTemplate) -> Posted {
    let api_server = MockServer::start().await;
    let (_proxy_url, node) = mount_network_config_mock(&api_server).await;
    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").unwrap();

    let draft_id = uuid::Uuid::new_v4();
    let task_id = uuid::Uuid::new_v4();
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .and(header("x-api-key", "test-key"))
        .and(header("content-type", "application/json"))
        .and(body_partial_json(json!({
            "poster_wallet_address": format!("{:#x}", signer.address()),
            "pickup_deadline_hours": 24,
            "title": "test task",
            "description": "a test",
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": draft_id,
            "payload_to_sign": format!("0xa9059cbb{}", "00".repeat(64)),
            "token_address": "0x20c0000000000000000000000000000000000000",
        })))
        .mount(&api_server)
        .await;
    let submit = || submit_mock(draft_id, &node);
    submit()
        .respond_with(first)
        .up_to_n_times(1)
        .mount(&api_server)
        .await;
    submit()
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": task_id,
            "status": "open",
            "submission_fee_status": "pending_confirmation",
        })))
        .mount(&api_server)
        .await;

    let mut args = base_args(
        Some(format!("{:#x}", signer.address())),
        Some(keystore_path.display().to_string()),
    );
    args.wallet_password_file = Some(password_path);
    let result = run(&ctx_for(&api_server, Some("test-key")), args).await;

    let requests = api_server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .map(|r| {
            (
                format!("{} {}", r.method, r.url.path()),
                r.url.query().map(String::from),
                r.headers
                    .get("x-api-key")
                    .map(|v| v.to_str().unwrap().to_string()),
                sent_body(&r),
            )
        })
        .collect();
    let hashes = node.tx_hashes().iter().map(|h| format!("{h:#x}")).collect();
    Posted {
        result,
        requests,
        hashes,
        draft_id,
        task_id,
    }
}

/// The whole request list: config, one prepare, `submits` equal submits, and
/// one fee transfer.
fn assert_requests(run: &Posted, submits: usize) {
    let [hash] = &run.hashes[..] else {
        panic!("one fee transfer: {:?}", run.hashes)
    };
    let key = Some("test-key".to_string());
    let submit: Seen = (
        format!("POST /task_drafts/{}/submit", run.draft_id),
        None,
        key.clone(),
        json!({ "signature": hash }),
    );
    let [config, prepare, rest @ ..] = &run.requests[..] else {
        panic!("config and prepare: {:?}", run.requests)
    };
    assert_eq!(
        (&*config.0, &config.1),
        ("GET /config/network", &None),
        "{config:?}"
    );
    assert_eq!(
        (&*prepare.0, &prepare.1, &prepare.2),
        ("POST /task_drafts", &None, &key)
    );
    assert_eq!(rest, vec![submit; submits]);
}

async fn assert_one_fee_and_repeated_submit(first: ResponseTemplate) {
    let run = post_against_submit(first).await;
    assert_requests(&run, 2);
    let v = envelope_value(&run.result.expect("post should succeed"));
    assert_eq!(v["data"]["task_id"], run.task_id.to_string());
}

#[tokio::test]
async fn post_submits_the_same_draft_and_hash_again_after_a_429() {
    assert_one_fee_and_repeated_submit(ResponseTemplate::new(429)).await;
}

#[tokio::test]
async fn post_submits_again_after_a_503() {
    assert_one_fee_and_repeated_submit(ResponseTemplate::new(503)).await;
}

#[tokio::test]
async fn post_does_not_repeat_a_refused_submit() {
    let refused = ResponseTemplate::new(402).set_body_json(json!({
        "error": "submission_fee_charge_failed",
        "message": "charge failed",
    }));
    let run = post_against_submit(refused).await;

    assert_requests(&run, 1);
    let err = run.result.expect_err("a refusal is final");
    let text = &err.recovery().expect("recovery").text;
    assert!(text.contains("task list --kind posted"), "{text}");
    assert!(
        err.to_string().contains("submission_fee_charge_failed"),
        "{err}"
    );
}

fn error_json(err: &CmdError) -> Value {
    Envelope::error(Environment::Local, false, err).error_json(err)
}

#[tokio::test]
async fn post_at_the_daily_limit_sends_one_prepare_and_no_fee() {
    const LIMIT: &str = "Daily task posting limit reached. It resets at 00:00 UTC.";
    let api_server = MockServer::start().await;
    let (_proxy_url, node) = mount_network_config_mock(&api_server).await;
    let signer = PrivateKeySigner::random();
    let tmp = tempfile::tempdir().expect("tempdir");
    let keystore_path = tmp.path().join("wallet.json");
    taskfast_agent::keystore::save_signer(&signer, &keystore_path, "pw").expect("keystore");
    let password_path = tmp.path().join("pw");
    std::fs::write(&password_path, b"pw").unwrap();
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "41234")
                .set_body_json(json!({
                    "error": "velocity_limit",
                    "message": LIMIT,
                    "retry_after_seconds": 41234,
                })),
        )
        .mount(&api_server)
        .await;
    let mut args = base_args(
        Some(format!("{:#x}", signer.address())),
        Some(keystore_path.display().to_string()),
    );
    args.wallet_password_file = Some(password_path);

    let err = run(&ctx_for(&api_server, Some("test-key")), args)
        .await
        .expect_err("the daily limit refuses the post");

    let sent: Vec<_> = api_server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect();
    assert_eq!(sent, ["GET /config/network", "POST /task_drafts"]);
    assert_eq!(node.tx_hashes(), Vec::<alloy_primitives::B256>::new());
    let v = error_json(&err);
    assert_eq!(v["error"]["message"], LIMIT);
    assert_eq!(v["error"]["code"], "rate_limited");
    assert_eq!(v["error"]["retry_after_seconds"], 41234);
    assert!(v["error"].get("partial").is_none());
    assert_eq!(err.exit_code(), taskfast_cli::exit::ExitCode::RateLimited);
}

#[tokio::test]
async fn post_does_not_repeat_a_submit_at_the_daily_limit() {
    let first = ResponseTemplate::new(429).set_body_json(json!({
        "error": "velocity_limit",
        "message": "Daily task posting limit reached",
    }));
    let run = post_against_submit(first).await;

    assert_requests(&run, 1);
    let err = run.result.expect_err("the daily limit is final");
    let v = error_json(&err);
    let message = v["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("Daily task posting limit reached"),
        "{message}"
    );
    assert!(v["error"].get("retry_after_seconds").is_none());
    let recovery = err.recovery().expect("recovery");
    assert_eq!(
        recovery.draft_id.as_deref(),
        Some(&*run.draft_id.to_string())
    );
    assert_eq!(recovery.signed_tx_hash, run.hashes[0]);
    assert!(v["error"].get("partial").is_some(), "{v}");
}

/// F1.2: the server's wait ends the post at once and reaches the caller.
async fn assert_one_submit_and_kept_wait(first: ResponseTemplate) -> CmdError {
    let run = post_against_submit(first).await;
    assert_requests(&run, 1);
    let err = run.result.expect_err("the wait is past the budget");
    let recovery = err.recovery().expect("recovery");
    assert_eq!(
        recovery.draft_id.as_deref(),
        Some(&*run.draft_id.to_string())
    );
    assert_eq!(recovery.signed_tx_hash, run.hashes[0]);
    err
}

#[tokio::test]
async fn post_keeps_the_wait_of_a_503_with_retry_after() {
    let first = ResponseTemplate::new(503).insert_header("Retry-After", "3600");
    let err = assert_one_submit_and_kept_wait(first).await;
    let text = &err.recovery().unwrap().text;
    assert!(text.contains("wait of 3600 s"), "{text}");
}

#[tokio::test]
async fn post_keeps_the_wait_of_a_429_with_retry_after() {
    let first = ResponseTemplate::new(429).insert_header("Retry-After", "3600");
    let err = assert_one_submit_and_kept_wait(first).await;
    assert_eq!(err.retry_after().map(|w| w.as_secs()), Some(3600));
    let text = &err.recovery().unwrap().text;
    assert!(text.contains("A task may already exist"), "{text}");
}

/// A `Retry-After` that is not a number counts as none.
#[tokio::test]
async fn post_submits_again_after_a_503_with_a_non_numeric_retry_after() {
    let first =
        ResponseTemplate::new(503).insert_header("Retry-After", "Sun, 06 Nov 1994 08:49:37 GMT");
    assert_one_fee_and_repeated_submit(first).await;
}

#[tokio::test]
async fn post_does_not_repeat_a_redirected_submit() {
    let first = ResponseTemplate::new(302).insert_header("Location", "/elsewhere");
    let run = post_against_submit(first).await;
    assert_requests(&run, 1);
    let err = run.result.expect_err("a redirect is final");
    assert!(err.to_string().contains("302"), "{err}");
}
