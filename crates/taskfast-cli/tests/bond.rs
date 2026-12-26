// SPDX-License-Identifier: MIT
//! End-to-end tests for `taskfast bond post` (gh#95).
//!
//! Dry-run covers the happy path without RPC mocks (no tx broadcast): it still
//! exercises the quote fetch, network-config resolution (token from
//! `default_stablecoin`), `taskRef` derivation, and calldata build. Error-
//! mapping tests pin the Auth-vs-Validation contract (exit 2 vs 4) for the
//! quote endpoint, plus the local-only guards (bad UUID, amount-below-quote).
//!
//! The live on-chain path (approve + `TaskBond.post` + report + verify poll)
//! requires mocking the full Tempo RPC surface — deferred to manual E2E, as in
//! `tests/escrow.rs`.

use std::path::PathBuf;

use alloy_signer_local::PrivateKeySigner;
use clap::Parser;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::bond::{run, BondStakeSource, Command, PostArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::tempo_session::{register_mock_rpc, MockTempoRpc};
use taskfast_cli::{Envelope, Environment};

const TASK_ID: &str = "00112233-4455-6677-8899-aabbccddeeff";
const TASK_BOND: &str = "0x31de2fd7d1d4bfcfb3d2b4bfc30f6b46f2b55db2";
const STABLECOIN: &str = "0x20C0000000000000000000000000000000000000";
const REQUIRED_AMOUNT: i64 = 5_000_000;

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

fn args_with_wallet(keystore: Option<String>, password: Option<PathBuf>) -> PostArgs {
    PostArgs {
        task_id: TASK_ID.into(),
        task_bond: Some(TASK_BOND.into()),
        token: None, // exercises the default_stablecoin path
        amount: None,
        source: BondStakeSource::OperatorSelf,
        keystore,
        wallet_password_file: password,
        wallet_address: None,
        rpc_url: Some(mock_node_url()),
        skip_allowance_check: false,
        receipt_timeout: None,
        verify_timeout: None,
    }
}

/// A `--rpc-url` served by a fresh in-memory node on the advertised chain.
/// gh#459 checks the node before the wallet under `--dry-run` too, so a
/// dry-run fixture can no longer point at a URL nothing answers.
fn mock_node_url() -> String {
    let url = format!("http://node-{}/", uuid::Uuid::new_v4().simple());
    let node = std::sync::Arc::new(MockTempoRpc::new());
    node.set_chain_id(42_431);
    register_mock_rpc(&url, node);
    url
}

fn base_args(keys: &Keys) -> PostArgs {
    args_with_wallet(
        Some(keys.keystore_path.display().to_string()),
        Some(keys.password_path.clone()),
    )
}

fn args_without_wallet() -> PostArgs {
    args_with_wallet(Some("/nonexistent/wallet.json".into()), None)
}

fn quote_json(bond_status: Option<&str>) -> Value {
    json!({
        "required_amount": REQUIRED_AMOUNT,
        "bond_status": bond_status,
        "tier": "high_assurance",
    })
}

fn network_config_json() -> Value {
    json!({
        "networks": {
            "testnet": {
                "chain_id": 42_431,
                "rpc_url": "http://127.0.0.1:4000/rpc/testnet",
                "wss_url": "wss://rpc.moderato.tempo.xyz",
                "explorer_url": "https://explore.testnet.tempo.xyz",
                "default_stablecoin": STABLECOIN,
                "task_bond_contract": TASK_BOND,
            }
        }
    })
}

/// Older/incomplete deployments: no `task_bond_contract` advertised.
fn network_config_json_without_task_bond() -> Value {
    let mut v = network_config_json();
    v["networks"]["testnet"]
        .as_object_mut()
        .unwrap()
        .remove("task_bond_contract");
    v
}

async fn mount_quote(server: &MockServer, status: u16, body: Value) {
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK_ID}/stake/quote")))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

async fn mount_network_config(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(network_config_json()))
        .mount(server)
        .await;
}

#[tokio::test]
async fn dry_run_emits_would_post_bond_with_derived_task_ref_and_default_token() {
    let server = MockServer::start().await;
    mount_quote(&server, 200, quote_json(Some("posting"))).await;
    mount_network_config(&server).await;
    let keys = fresh_keys();

    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;

    let env = run(&ctx, Command::Post(base_args(&keys)))
        .await
        .expect("dry-run ok");
    let v = envelope_value(&env);

    assert_eq!(v["dry_run"], true);
    let data = &v["data"];
    assert_eq!(data["action"], "would_post_bond");
    assert_eq!(data["task_id"], TASK_ID);
    // token defaults to the deployment's default_stablecoin (lower-cased hex).
    assert_eq!(
        data["token"].as_str().unwrap().to_lowercase(),
        STABLECOIN.to_lowercase()
    );
    assert_eq!(data["amount"], REQUIRED_AMOUNT);
    // taskRef = 16 zero bytes ++ task UUID (32 bytes → 66-char 0x hex).
    let task_ref = data["task_ref"].as_str().unwrap();
    assert_eq!(task_ref.len(), 66, "task_ref must be 0x + 64 hex chars");
    assert!(
        task_ref.starts_with("0x00000000000000000000000000000000"),
        "high 16 bytes must be zero: {task_ref}"
    );
    assert!(task_ref.ends_with("00112233445566778899aabbccddeeff"));
    // salt is random 32 bytes; calldata is present.
    assert_eq!(data["salt"].as_str().unwrap().len(), 66);
    assert!(data["post_calldata"].as_str().unwrap().starts_with("0x"));
}

/// `--dry-run` still opens the keystore: a `--wallet-address` that is not the
/// keystore's must be refused, as on the live path.
#[tokio::test]
async fn dry_run_still_validates_the_keystore_against_wallet_address() {
    let server = MockServer::start().await;
    mount_quote(&server, 200, quote_json(Some("posting"))).await;
    mount_network_config(&server).await;
    let keys = fresh_keys();

    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;
    let mut args = base_args(&keys);
    args.wallet_address = Some("0x0000000000000000000000000000000000000099".into());

    let err = run(&ctx, Command::Post(args))
        .await
        .expect_err("wallet address mismatch");
    match err {
        CmdError::Usage(m) => assert!(m.contains("does not match"), "msg: {m}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn task_bond_defaults_to_server_advertised_contract() {
    let server = MockServer::start().await;
    mount_quote(&server, 200, quote_json(Some("posting"))).await;
    mount_network_config(&server).await;
    let keys = fresh_keys();

    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;

    let mut args = base_args(&keys);
    args.task_bond = None; // no flag/env: server's task_bond_contract wins
    let env = run(&ctx, Command::Post(args)).await.expect("dry-run ok");
    let v = envelope_value(&env);
    assert_eq!(
        v["data"]["task_bond"].as_str().unwrap().to_lowercase(),
        TASK_BOND.to_lowercase()
    );
}

#[tokio::test]
async fn missing_task_bond_everywhere_fails_closed() {
    let server = MockServer::start().await;
    mount_quote(&server, 200, quote_json(Some("posting"))).await;
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(network_config_json_without_task_bond()),
        )
        .mount(&server)
        .await;
    let keys = fresh_keys();

    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;

    let mut args = base_args(&keys);
    args.task_bond = None;
    let err = run(&ctx, Command::Post(args))
        .await
        .expect_err("no contract anywhere must fail");
    match err {
        CmdError::Server(msg) => assert!(msg.contains("task_bond_contract"), "msg: {msg}"),
        other => panic!("expected Server, got {other:?}"),
    }
}

#[tokio::test]
async fn already_posted_bond_short_circuits() {
    let server = MockServer::start().await;
    mount_quote(&server, 200, quote_json(Some("posted"))).await;
    let keys = fresh_keys();
    let ctx = ctx_for(&server, Some("test-key"));

    let env = run(&ctx, Command::Post(base_args(&keys)))
        .await
        .expect("already-posted is success");
    let v = envelope_value(&env);
    assert_eq!(v["data"]["action"], "already_posted");
    assert_eq!(v["data"]["bond_status"], "posted");
}

#[tokio::test]
async fn amount_below_quote_is_usage_error() {
    let server = MockServer::start().await;
    mount_quote(&server, 200, quote_json(Some("posting"))).await;
    let keys = fresh_keys();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;

    let mut args = base_args(&keys);
    args.amount = Some(REQUIRED_AMOUNT - 1);
    let err = run(&ctx, Command::Post(args))
        .await
        .expect_err("below-quote must fail");
    match err {
        CmdError::Usage(msg) => assert!(msg.contains("required_amount"), "msg: {msg}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn bad_task_uuid_is_usage_error_without_http() {
    let server = MockServer::start().await; // no mocks: must fail before any request
    let keys = fresh_keys();
    let ctx = ctx_for(&server, Some("test-key"));

    let mut args = base_args(&keys);
    args.task_id = "not-a-uuid".into();
    let err = run(&ctx, Command::Post(args))
        .await
        .expect_err("bad uuid must fail");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn bad_task_bond_address_is_usage_error() {
    let server = MockServer::start().await;
    mount_quote(&server, 200, quote_json(Some("posting"))).await;
    let keys = fresh_keys();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;

    let mut args = base_args(&keys);
    args.task_bond = Some("0xnothex".into());
    let err = run(&ctx, Command::Post(args))
        .await
        .expect_err("bad task-bond must fail");
    match err {
        CmdError::Usage(msg) => assert!(msg.contains("task-bond"), "msg: {msg}"),
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn quote_403_maps_to_auth() {
    let server = MockServer::start().await;
    mount_quote(&server, 403, json!({ "error": "not_operator_of_record" })).await;
    let keys = fresh_keys();
    let ctx = ctx_for(&server, Some("test-key"));

    let err = run(&ctx, Command::Post(base_args(&keys)))
        .await
        .expect_err("403 must fail");
    assert!(matches!(err, CmdError::Auth(_)), "got {err:?}");
}

#[tokio::test]
async fn quote_409_maps_to_validation() {
    let server = MockServer::start().await;
    mount_quote(&server, 409, json!({ "error": "not_high_assurance" })).await;
    let keys = fresh_keys();
    let ctx = ctx_for(&server, Some("test-key"));

    let err = run(&ctx, Command::Post(base_args(&keys)))
        .await
        .expect_err("409 must fail");
    assert!(matches!(err, CmdError::Validation { .. }), "got {err:?}");
}

#[test]
fn adr_0015_source_external_backer_is_a_parse_error_and_operator_self_parses() {
    let ok = PostArgs::try_parse_from(["post", TASK_ID, "--source", "operator-self"])
        .expect("operator-self parses");
    assert_eq!(ok.source, BondStakeSource::OperatorSelf);

    let err = PostArgs::try_parse_from(["post", TASK_ID, "--source", "external-backer"])
        .expect_err("external-backer must not parse");
    assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue, "{err}");
}

const NOT_POSTING_STATUSES: [Option<&str>; 6] = [
    None,
    Some("none"),
    Some("released"),
    Some("slashed"),
    Some("failed"),
    Some("unheard-of"),
];

async fn assert_only_the_quote_was_requested(server: &MockServer, context: &str) {
    let seen: Vec<String> = server
        .received_requests()
        .await
        .expect("request recording")
        .iter()
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect();
    assert_eq!(
        seen,
        vec![format!("GET /tasks/{TASK_ID}/stake/quote")],
        "{context}"
    );
}

#[tokio::test]
async fn gc1_gc2_gc3_not_posting_is_refused_before_wallet_network_and_report_even_with_overrides() {
    for status in NOT_POSTING_STATUSES {
        for dry_run in [false, true] {
            for task_bond in [Some(TASK_BOND.to_string()), None] {
                let context =
                    format!("status={status:?} dry_run={dry_run} task_bond={task_bond:?}");
                let server = MockServer::start().await;
                mount_quote(&server, 200, quote_json(status)).await;
                mount_network_config(&server).await;
                let mut ctx = ctx_for(&server, Some("test-key"));
                ctx.dry_run = dry_run;
                let mut args = args_without_wallet();
                args.task_bond = task_bond;

                let err = run(&ctx, Command::Post(args)).await.expect_err(&context);

                match err {
                    CmdError::Validation { code, message } => {
                        assert_eq!(code, "bond_not_posting", "{context}");
                        assert!(message.contains("nothing was sent"), "{context}: {message}");
                        let reported = match status {
                            Some(s) => format!("{s:?}"),
                            None => "null".to_string(),
                        };
                        assert!(
                            message.contains(&format!("bond_status {reported}, not `posting`")),
                            "{context}: {message}"
                        );
                    }
                    other => panic!("{context}: expected Validation, got {other:?}"),
                }
                assert_only_the_quote_was_requested(&server, &context).await;
            }
        }
    }
}

#[tokio::test]
async fn gc5_posted_stays_the_no_op_even_with_an_override_and_no_wallet() {
    let server = MockServer::start().await;
    mount_quote(&server, 200, quote_json(Some("posted"))).await;
    let args = args_without_wallet();

    let env = run(&ctx_for(&server, Some("test-key")), Command::Post(args))
        .await
        .expect("posted is a no-op");

    assert_eq!(envelope_value(&env)["data"]["action"], "already_posted");
    assert_only_the_quote_was_requested(&server, "posted").await;
}

#[tokio::test]
async fn gc6_posting_with_an_override_still_reaches_the_network_config() {
    let server = MockServer::start().await;
    mount_quote(&server, 200, quote_json(Some("posting"))).await;
    mount_network_config(&server).await;
    let keys = fresh_keys();
    let mut ctx = ctx_for(&server, Some("test-key"));
    ctx.dry_run = true;

    let env = run(&ctx, Command::Post(base_args(&keys)))
        .await
        .expect("posting proceeds");

    assert_eq!(envelope_value(&env)["data"]["action"], "would_post_bond");
}

const SYNTHETIC_BOND_ADDRESS: &str = "0x00000000000000000000000000000000000b0b0b";

struct CliRun {
    stdout: String,
    stderr: String,
    code: Option<i32>,
    paths: Vec<String>,
}

impl CliRun {
    fn diagnostics(&self) -> String {
        format!("stdout={:?} stderr={:?}", self.stdout, self.stderr)
    }

    fn error(&self, context: &str) -> Value {
        let envelope: Value = serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!("{context}: no JSON envelope ({e}): {}", self.diagnostics())
        });
        assert_eq!(envelope["ok"], false, "{context}: {}", self.diagnostics());
        envelope["error"].clone()
    }
}

async fn run_cli_with_bond_address(status: &str, bond_address: &str, dry_run: bool) -> CliRun {
    let server = MockServer::start().await;
    mount_quote(&server, 200, quote_json(Some(status))).await;
    let mut network = network_config_json();
    network["networks"]["testnet"]["rpc_url"] = json!(format!("{}/rpc/testnet", server.uri()));
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(network))
        .mount(&server)
        .await;
    // gh#459: the node is checked before the wallet, dry run or not, and this
    // case runs the real binary — so the proxy route has to answer as a node.
    Mock::given(method("POST"))
        .and(path("/rpc/testnet"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0", "id": 1, "result": "0xa5bf",
        })))
        .mount(&server)
        .await;
    let home = tempfile::tempdir().expect("private home");
    let (api_base, bond_address, home_path) = (
        server.uri(),
        bond_address.to_string(),
        home.path().to_path_buf(),
    );
    let password = home_path.join("pw");
    std::fs::write(&password, b"pw").expect("write password");
    let output = tokio::task::spawn_blocking(move || {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
        command
            .current_dir(&home_path)
            .env_clear()
            .env("HOME", &home_path)
            .env("TMPDIR", &home_path)
            .env("BOND_ADDRESS", bond_address)
            .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
            .args(["--api-base", &api_base, "--api-key", "k"])
            .args(["bond", "post", TASK_ID])
            .args(["--keystore", "/nonexistent/wallet.json"])
            .args(["--wallet-password-file", &password.display().to_string()]);
        if dry_run {
            command.arg("--dry-run");
        }
        command.output().expect("run taskfast")
    })
    .await
    .unwrap();
    let paths = server
        .received_requests()
        .await
        .expect("request recording")
        .iter()
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect();
    CliRun {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        code: output.status.code(),
        paths,
    }
}

#[tokio::test]
async fn bond_address_env_does_not_bypass_the_posting_guard_in_the_binary() {
    let quote_only = vec![format!("GET /tasks/{TASK_ID}/stake/quote")];
    for status in ["none", "released"] {
        for dry_run in [false, true] {
            for address in [SYNTHETIC_BOND_ADDRESS, "0xnothex"] {
                let context = format!("status={status} dry_run={dry_run} BOND_ADDRESS={address}");

                let run = run_cli_with_bond_address(status, address, dry_run).await;

                assert_eq!(run.code, Some(7), "{context}: {}", run.diagnostics());
                let error = run.error(&context);
                assert_eq!(error["code"], "validation", "{context}");
                let message = error["message"].as_str().expect("message");
                assert!(
                    message.contains("[bond_not_posting]"),
                    "{context}: {message}"
                );
                assert!(
                    message.contains(&format!("bond_status {status:?}, not `posting`")),
                    "{context}: {message}"
                );
                assert!(message.contains("nothing was sent"), "{context}: {message}");
                assert_eq!(run.paths, quote_only, "{context}");
            }
        }
    }
}

#[tokio::test]
async fn bond_address_env_is_read_by_the_binary_when_the_server_reports_posting() {
    let bad = run_cli_with_bond_address("posting", "0xnothex", true).await;
    assert_eq!(bad.code, Some(2), "{}", bad.diagnostics());
    let error = bad.error("bad address");
    assert_eq!(error["code"], "usage");
    let message = error["message"].as_str().expect("message");
    assert!(message.contains("--task-bond `0xnothex`"), "{message}");
    assert_eq!(bad.paths, vec![format!("GET /tasks/{TASK_ID}/stake/quote")]);

    let good = run_cli_with_bond_address("posting", SYNTHETIC_BOND_ADDRESS, true).await;
    assert_eq!(good.code, Some(5), "{}", good.diagnostics());
    assert_eq!(good.error("good address")["code"], "keystore");
    // gh#459: the node now answers before the keystore is opened, so the proxy
    // route is in the trail too.
    assert_eq!(
        good.paths,
        vec![
            format!("GET /tasks/{TASK_ID}/stake/quote"),
            "GET /config/network".to_string(),
            "POST /rpc/testnet".to_string(),
        ]
    );
}
