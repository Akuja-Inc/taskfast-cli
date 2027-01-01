// SPDX-License-Identifier: MIT
//! End-to-end tests for `taskfast init`.
//!
//! Covers the full command pipeline (api-key resolution, validate,
//! readiness, wallet provisioning, config persistence, final readiness)
//! against a wiremock server.

use std::fs;
use std::path::PathBuf;

use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::init::{run, run_with, Args};
use taskfast_cli::cmd::init_tui::DialoguerPrompter;
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::config::Config;
use taskfast_cli::{Envelope, Environment};

mod common;
use common::private_tempdir;

const BYOW_ADDRESS: &str = "0xdEaDbEeF00000000000000000000000000000001";

fn ctx_for(server: &MockServer, key: Option<&str>, config_path: PathBuf, dry_run: bool) -> Ctx {
    Ctx {
        api_key: key.map(String::from),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path,
        dry_run,
        quiet: true,
        ..Default::default()
    }
}

fn base_args() -> Args {
    Args {
        wallet_address: None,
        generate_wallet: false,
        wallet_password_file: None,
        keystore_path: None,
        skip_wallet: false,
        fund: false,
        human_api_key: None,
        agent_name: "taskfast-agent".into(),
        agent_description: "Headless agent registered via taskfast init".into(),
        agent_capabilities: Vec::new(),
        webhook_url: None,
        webhook_secret_file: None,
        webhook_events: Vec::new(),
        no_default_events: false,
        no_interactive: true,
    }
}

/// `base_args()` plus the one thing a keyless run now has to carry before
/// `POST /new` is tried (gh#238 review, P1): a wallet signal. A fresh
/// agent never has a wallet, so without one the preflight stops the run
/// before any request.
fn keyless_args() -> Args {
    Args {
        skip_wallet: true,
        ..base_args()
    }
}

fn config_path_in(dir: &std::path::Path) -> PathBuf {
    dir.join(".taskfast").join("config.json")
}

fn envelope_value(env: &Envelope) -> serde_json::Value {
    serde_json::to_value(env).expect("serialize envelope")
}

async fn mount_profile_active(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "00000000-0000-0000-0000-000000000042",
            "name": "alice",
            "status": "active",
            "capabilities": ["coding"],
        })))
        .mount(server)
        .await;
}

async fn mount_readiness(server: &MockServer, wallet_status: &str, ready_to_work: bool) {
    let funded_status = if wallet_status == "complete" {
        "complete"
    } else {
        "no_wallet"
    };
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ready_to_work": ready_to_work,
            "checks": {
                "api_key": {"status": "complete"},
                "wallet": {"status": wallet_status},
                "funded": {"status": funded_status},
                "webhook": {"status": "not_configured", "required": false},
            },
            "settlement_domain": {
                "chain_id": 42431,
                "verifying_contract": "0x0000000000000000000000000000000000000000",
            },
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn byow_happy_path_registers_wallet_and_writes_env_file() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;

    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .and(body_partial_json(json!({
            "tempo_wallet_address": BYOW_ADDRESS,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tempo_wallet_address": BYOW_ADDRESS,
            "payout_method": "tempo_wallet",
            "payment_method": "tempo",
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let mut args = base_args();
    args.wallet_address = Some(BYOW_ADDRESS.to_string());

    let envelope = run(
        &ctx_for(&server, Some("test-key"), cfg_path.clone(), false),
        args,
    )
    .await
    .expect("init should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["wallet"]["status"], "byo_registered");
    assert_eq!(v["data"]["wallet"]["address"], BYOW_ADDRESS);
    assert_eq!(v["data"]["config_file"]["written"], true);

    // Config exists and carries the registered address + api key.
    // `api_base` and `network` are no longer persisted — both derive from
    // `environment` at runtime.
    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(loaded.api_key.as_deref(), Some("test-key"));
    assert_eq!(loaded.wallet_address.as_deref(), Some(BYOW_ADDRESS));
    assert_eq!(loaded.environment, Some(Environment::Local));
}

#[tokio::test]
async fn byow_409_already_configured_returns_validation_error() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;

    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .and(body_partial_json(json!({
            "tempo_wallet_address": BYOW_ADDRESS,
        })))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "wallet_already_configured",
            "message": "agent already has a tempo wallet configured",
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let mut args = base_args();
    args.wallet_address = Some(BYOW_ADDRESS.to_string());

    let err = run(
        &ctx_for(&server, Some("test-key"), cfg_path.clone(), false),
        args,
    )
    .await
    .expect_err("409 wallet_already_configured with explicit address must error");

    match err {
        CmdError::Validation { code, .. } => {
            assert_eq!(code, "wallet_already_configured");
        }
        other => panic!("expected Validation error, got {other:?}"),
    }
}

#[tokio::test]
async fn generate_wallet_409_already_configured_returns_validation_error_and_cleans_up() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;

    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "wallet_already_configured",
            "message": "agent already has a tempo wallet configured",
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let pw_path = tmp.path().join("pw");
    fs::write(&pw_path, "s3kret\n").unwrap();
    let keystore_path = tmp.path().join("wallet.json");

    let mut args = base_args();
    args.generate_wallet = true;
    args.wallet_password_file = Some(pw_path);
    args.keystore_path = Some(keystore_path.clone());

    let err = run(
        &ctx_for(&server, Some("test-key"), cfg_path.clone(), false),
        args,
    )
    .await
    .expect_err("409 wallet_already_configured with generate_wallet must error");

    match err {
        CmdError::Validation { code, .. } => {
            assert_eq!(code, "wallet_already_configured");
        }
        other => panic!("expected Validation error, got {other:?}"),
    }
    assert!(
        !keystore_path.exists(),
        "keystore must be cleaned up on failed registration"
    );
}

#[tokio::test]
async fn generate_wallet_keeps_the_keystore_when_registration_fails_with_a_server_error() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let pw_path = tmp.path().join("pw");
    fs::write(&pw_path, "s3kret\n").unwrap();
    let keystore_path = tmp.path().join("wallet.json");

    let mut args = base_args();
    args.generate_wallet = true;
    args.wallet_password_file = Some(pw_path);
    args.keystore_path = Some(keystore_path.clone());

    let err = run(
        &ctx_for(&server, Some("test-key"), cfg_path.clone(), false),
        args,
    )
    .await
    .expect_err("a 503 on wallet registration must fail the run");

    let signer = taskfast_agent::keystore::load_signer(&keystore_path, "s3kret")
        .expect("the keystore of an unconfirmed registration must survive");
    let address = format!("0x{}", hex::encode(signer.address().as_slice()));
    let msg = err.to_string();
    assert!(msg.contains(&address), "{msg}");
    assert!(msg.contains(keystore_path.to_str().unwrap()), "{msg}");
    assert!(msg.contains("may not be registered"), "{msg}");
    let config = format!("'{}'", cfg_path.to_str().unwrap());
    assert!(
        msg.contains(&format!(
            "replacing `--generate-wallet` with `--wallet-address {address}` and keeping `--config {config}`"
        )),
        "{msg}"
    );
    let skip = msg
        .find(&format!(
            "1. Save the agent key: rerun `init` with `--skip-wallet`, `--config {config}`"
        ))
        .unwrap_or_else(|| panic!("{msg}"));
    let check = msg.find("2. Check that exact address").expect(&msg);
    let record = msg.find("3. If it is registered there").expect(&msg);
    let set = msg.find("config set wallet_address").expect(&msg);
    assert!(skip < check && check < record && record < set, "{msg}");
}

#[tokio::test]
async fn generate_wallet_keeps_the_keystore_when_the_registration_reply_is_lost() {
    let profile = json!({
        "id": "00000000-0000-0000-0000-000000000042",
        "name": "alice",
        "status": "active",
        "capabilities": ["coding"],
    })
    .to_string();
    let readiness = json!({
        "ready_to_work": false,
        "checks": {
            "api_key": {"status": "complete"},
            "wallet": {"status": "missing"},
            "funded": {"status": "no_wallet"},
            "webhook": {"status": "not_configured", "required": false},
        },
        "settlement_domain": {
            "chain_id": 42431,
            "verifying_contract": "0x0000000000000000000000000000000000000000",
        },
    })
    .to_string();
    let (base, lost) = common::lost_reply_server(
        "/agents/me/wallet",
        vec![("/agents/me", profile), ("/agents/me/readiness", readiness)],
    );

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let pw_path = tmp.path().join("pw");
    fs::write(&pw_path, "s3kret\n").unwrap();
    let keystore_path = tmp.path().join("wallet.json");

    let mut args = base_args();
    args.generate_wallet = true;
    args.wallet_password_file = Some(pw_path);
    args.keystore_path = Some(keystore_path.clone());

    let ctx = Ctx {
        api_key: Some("test-key".into()),
        environment: Environment::Local,
        api_base: Some(base),
        config_path: cfg_path,
        quiet: true,
        ..Default::default()
    };
    let err = run(&ctx, args)
        .await
        .expect_err("a lost reply on wallet registration must fail the run");

    let signer = taskfast_agent::keystore::load_signer(&keystore_path, "s3kret")
        .expect("the keystore of an unconfirmed registration must survive");
    let address = format!("0x{}", hex::encode(signer.address().as_slice()));
    let sent = lost.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].to_lowercase().contains(&address), "{sent:?}");
    let msg = err.to_string();
    assert!(msg.contains(&address), "{msg}");
    assert!(msg.contains(keystore_path.to_str().unwrap()), "{msg}");
    assert!(msg.contains("may not be registered"), "{msg}");
}

#[tokio::test]
async fn a_saved_config_key_makes_the_check_the_first_step() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    Config {
        api_key: Some("test-key".into()),
        ..Config::default()
    }
    .save(&cfg_path)
    .unwrap();
    let pw_path = tmp.path().join("pw");
    fs::write(&pw_path, "s3kret\n").unwrap();

    let mut args = base_args();
    args.generate_wallet = true;
    args.wallet_password_file = Some(pw_path);
    args.keystore_path = Some(tmp.path().join("wallet.json"));

    let err = run(
        &ctx_for(&server, Some("test-key"), cfg_path.clone(), false),
        args,
    )
    .await
    .expect_err("a 503 on wallet registration must fail the run");

    let msg = err.to_string();
    assert!(!msg.contains("--skip-wallet"), "{msg}");
    let check = msg.find("1. Check that exact address").expect(&msg);
    let record = msg.find("2. If it is registered there").expect(&msg);
    let set = msg.find("config set wallet_address").expect(&msg);
    assert!(check < record && record < set, "{msg}");
}

#[tokio::test]
async fn new_agent_wallet_server_error_tells_the_operator_to_save_the_agent_key_before_config_set()
{
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agents"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": MINTED_AGENT_ID,
            "api_key": MINTED_KEY,
            "name": "taskfast-agent",
            "status": "active",
        })))
        .mount(&server)
        .await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let pw_path = tmp.path().join("pw");
    fs::write(&pw_path, "s3kret\n").unwrap();

    let mut args = base_args();
    args.human_api_key = Some("tf_user_test".into());
    args.generate_wallet = true;
    args.wallet_password_file = Some(pw_path);
    args.keystore_path = Some(tmp.path().join("wallet.json"));

    let err = run(&ctx_for(&server, None, cfg_path.clone(), false), args)
        .await
        .expect_err("a 503 on wallet registration must fail the run");

    let msg = err.to_string();
    let config = format!("'{}'", cfg_path.to_str().unwrap());
    let skip = msg
        .find(&format!("`--skip-wallet`, `--config {config}`"))
        .unwrap_or_else(|| panic!("{msg}"));
    let check = msg.find("2. Check that exact address").expect(&msg);
    let record = msg.find("config set wallet_address").expect(&msg);
    assert!(skip < check && check < record, "{msg}");
    assert!(!msg.contains(MINTED_KEY), "{msg}");
}

#[cfg(unix)]
#[tokio::test]
async fn quiet_still_prints_the_kept_keystore_note_to_stderr() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let dir = tmp.path().to_path_buf();
    fs::write(dir.join("pw"), "s3kret\n").unwrap();
    let base = server.uri();
    let out = tokio::task::spawn_blocking({
        let dir = dir.clone();
        move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
                .current_dir(&dir)
                .env_clear()
                .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
                .args(["--api-base", &base, "--api-key", "k", "--quiet"])
                .args(["--config", ".taskfast/config.json"])
                .args(["init", "--generate-wallet", "--no-interactive"])
                .args(["--wallet-password-file", "pw", "--keystore-path"])
                .arg(dir.join("ks.json"))
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let keystore = dir.join("ks.json");
    let signer = taskfast_agent::keystore::load_signer(&keystore, "s3kret").unwrap();
    let address = format!("0x{}", hex::encode(signer.address().as_slice()));
    assert!(stderr.contains(&address), "{stderr}");
    assert!(stderr.contains(keystore.to_str().unwrap()), "{stderr}");
}

#[tokio::test]
async fn init_provisions_webhook_and_subscriptions_end_to_end() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", false).await;

    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks"))
        .and(body_partial_json(json!({
            "url": "https://example.com/init-hook",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created_at": "2026-04-13T00:00:00Z",
            "updated_at": "2026-04-13T00:00:00Z",
            "url": "https://example.com/init-hook",
            "events": ["task_assigned"],
            "secret": "whsec_first_time_only",
        })))
        .mount(&server)
        .await;

    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks/subscriptions"))
        .and(body_partial_json(json!({
            "subscribed_event_types": ["task_assigned"],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "available_event_types": ["task_assigned", "bid_accepted"],
            "subscribed_event_types": ["task_assigned"],
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let secret_file = tmp.path().join("hook.secret");
    let mut args = base_args();
    args.skip_wallet = true;
    args.webhook_url = Some("https://example.com/init-hook".into());
    args.webhook_secret_file = Some(secret_file.clone());
    args.webhook_events = vec!["task_assigned".into()];

    let envelope = run(
        &ctx_for(&server, Some("test-key"), config_path_in(tmp.path()), false),
        args,
    )
    .await
    .expect("init with webhook provisioning must succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["webhook"]["status"], "registered", "{v}");
    assert_eq!(v["data"]["webhook"]["secret_returned"], true);
    assert_eq!(v["data"]["webhook"]["secret_persisted"], true);
    assert_eq!(v["data"]["webhook"]["subscribed"], json!(["task_assigned"]));

    let secret_contents = std::fs::read_to_string(&secret_file).unwrap();
    assert_eq!(secret_contents, "whsec_first_time_only");
}

#[tokio::test]
async fn skips_wallet_when_server_already_has_one() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", true).await;

    let tmp = private_tempdir();
    let args = base_args();

    let envelope = run(
        &ctx_for(&server, Some("test-key"), config_path_in(tmp.path()), false),
        args,
    )
    .await
    .expect("init should succeed without wallet flags");

    let v = envelope_value(&envelope);
    assert_eq!(v["data"]["wallet"]["status"], "already_configured");
    assert_eq!(v["data"]["ready_to_work"], true);
}

#[tokio::test]
async fn skip_wallet_flag_bypasses_provisioning_even_when_missing() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;

    let tmp = private_tempdir();
    let mut args = base_args();
    args.skip_wallet = true;

    let envelope = run(
        &ctx_for(&server, Some("test-key"), config_path_in(tmp.path()), false),
        args,
    )
    .await
    .expect("--skip-wallet should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["data"]["wallet"]["status"], "skipped");
    // Final readiness reflects server state, not caller intent.
    assert_eq!(v["data"]["ready_to_work"], false);
}

#[tokio::test]
async fn dry_run_byow_skips_registration_and_env_write() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    // Deliberately no /agents/me/wallet mock — a hit would 404 and fail the test.

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let mut args = base_args();
    args.wallet_address = Some(BYOW_ADDRESS.to_string());

    let envelope = run(
        &ctx_for(&server, Some("test-key"), cfg_path.clone(), true),
        args,
    )
    .await
    .expect("dry-run should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["wallet"]["status"], "skipped");
    assert_eq!(v["data"]["config_file"]["written"], false);
    assert_eq!(v["data"]["config_file"]["would_write"], true);
    assert!(!cfg_path.exists(), "dry-run must not write config file");
}

#[tokio::test]
async fn inactive_agent_status_surfaces_validation_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "alice",
            "status": "suspended",
            "capabilities": [],
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let args = base_args();

    let err = run(
        &ctx_for(&server, Some("test-key"), config_path_in(tmp.path()), false),
        args,
    )
    .await
    .expect_err("suspended → Validation");

    match err {
        CmdError::Validation { code, .. } => assert_eq!(code, "agent_not_active"),
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[tokio::test]
async fn init_rejects_unknown_agent_status_as_not_active() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "alice",
            "status": "suspended_pending_review",
            "capabilities": [],
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let err = run(
        &ctx_for(&server, Some("test-key"), cfg_path.clone(), false),
        base_args(),
    )
    .await
    .expect_err("unknown status must fail closed before provisioning");

    match err {
        CmdError::Validation { code, message } => {
            assert_eq!(code, "agent_not_active");
            assert!(
                message.contains("suspended_pending_review"),
                "message must retain server status: {message}"
            );
        }
        other => panic!("expected Validation, got {other:?}"),
    }
    assert!(!cfg_path.exists(), "inactive agent must not write config");
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 1, "must stop after profile validation");
}

#[tokio::test]
async fn api_key_falls_back_to_config_when_ctx_is_empty() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", true).await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let seed = Config {
        api_key: Some("from-config".into()),
        ..Config::default()
    };
    seed.save(&cfg_path).unwrap();

    let args = base_args();
    let envelope = run(&ctx_for(&server, None, cfg_path.clone(), false), args)
        .await
        .expect("should pick up api_key from config");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);

    // Re-saved config still carries that key.
    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(loaded.api_key.as_deref(), Some("from-config"));
}

#[tokio::test]
async fn missing_api_key_everywhere_errors_cleanly() {
    // Before gh#238 a keyless run stopped here. Now it first tries
    // `POST /new`; against a deployment that does not offer the route
    // (the switch is off: 404) it ends on the very same error and exit
    // code, so orchestrators keyed on `missing_api_key` keep working.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": "not_found",
            "message": "The requested resource does not exist",
        })))
        .expect(1)
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let args = keyless_args();

    let err = run(&ctx_for(&server, None, cfg_path.clone(), false), args)
        .await
        .expect_err("no key anywhere + route off → MissingApiKey");
    assert!(matches!(err, CmdError::MissingApiKey), "got {err:?}");
    assert!(!cfg_path.exists(), "nothing may be saved on a refusal");
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 1, "only POST /new, exactly once");
}

#[tokio::test]
async fn generate_wallet_without_password_errors_as_usage() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;

    let tmp = private_tempdir();
    let mut args = base_args();
    args.generate_wallet = true;
    // No wallet_password_file; no TASKFAST_WALLET_PASSWORD env var.
    // (Tests run with whatever env the harness has; the env var is unset
    // in CI. If a developer has it set locally, clear it or skip.)
    let _ = std::env::var("TASKFAST_WALLET_PASSWORD").map(|_| {
        eprintln!("note: TASKFAST_WALLET_PASSWORD is set in the harness env; skipping");
    });
    if std::env::var("TASKFAST_WALLET_PASSWORD").is_ok() {
        return;
    }

    let err = run(
        &ctx_for(&server, Some("test-key"), config_path_in(tmp.path()), false),
        args,
    )
    .await
    .expect_err("missing password → Usage");
    match err {
        CmdError::Usage(msg) => {
            assert!(
                msg.contains("--wallet-password-file"),
                "message should mention the flag: {msg}"
            );
        }
        other => panic!("expected Usage, got {other:?}"),
    }
}

#[tokio::test]
async fn generate_wallet_with_password_file_persists_keystore_and_registers() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;

    // Accept any POST /agents/me/wallet (address is dynamic — freshly
    // generated signer) and echo it back. Registration carries no
    // readiness claim (server gh#1172); readiness comes from the
    // /agents/me/readiness mock above.
    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tempo_wallet_address": "0x0000000000000000000000000000000000000000",
            "payout_method": "tempo_wallet",
            "payment_method": "tempo",
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let pw_path = tmp.path().join("pw");
    fs::write(&pw_path, "s3kret\n").unwrap();
    let keystore_path = tmp.path().join("wallet.json");

    let mut args = base_args();
    args.generate_wallet = true;
    args.wallet_password_file = Some(pw_path);
    args.keystore_path = Some(keystore_path.clone());

    let envelope = run(
        &ctx_for(&server, Some("test-key"), cfg_path.clone(), false),
        args,
    )
    .await
    .expect("generate path should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["data"]["wallet"]["status"], "generated");
    let addr = v["data"]["wallet"]["address"]
        .as_str()
        .expect("address string");
    assert!(addr.starts_with("0x") && addr.len() == 42, "addr: {addr}");
    assert_eq!(
        v["data"]["wallet"]["keystore_path"],
        keystore_path.display().to_string()
    );

    assert!(keystore_path.exists(), "keystore must be written");

    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(
        loaded.keystore_path.as_deref(),
        Some(keystore_path.as_path())
    );
    assert_eq!(
        loaded.wallet_address.as_deref().map(str::to_lowercase),
        Some(addr.to_lowercase())
    );
}

// ---- am-z58: --human-api-key headless mint path ----

const MINTED_AGENT_ID: &str = "11111111-1111-1111-1111-111111111111";
const MINTED_KEY: &str = "am_live_minted_0123456789abcdef";

#[tokio::test]
async fn human_api_key_mints_agent_then_continues_with_returned_key() {
    let server = MockServer::start().await;

    // gh#238: a PAT is preferred over the no-credential route, which must
    // not be touched — every `POST /new` spends the caller's daily quota.
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(201).set_body_json(new_agent_body()))
        .expect(0)
        .mount(&server)
        .await;

    // POST /agents — PAT-authed mint. Body carries the required fields;
    // owner_id is derived server-side from the PAT, so the CLI omits it.
    Mock::given(method("POST"))
        .and(path("/agents"))
        .and(body_partial_json(json!({
            "name": "taskfast-agent",
            "capabilities": ["general"],
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": MINTED_AGENT_ID,
            "api_key": MINTED_KEY,
            "name": "taskfast-agent",
            "status": "active",
        })))
        .mount(&server)
        .await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", true).await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let mut args = base_args();
    args.human_api_key = Some("tf_user_test".into());

    // Ctx carries no agent key — forces the mint branch.
    let envelope = run(&ctx_for(&server, None, cfg_path.clone(), false), args)
        .await
        .expect("mint path should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["agent"]["action"], "minted");
    assert_eq!(v["data"]["agent"]["id"], MINTED_AGENT_ID);

    // Config carries the minted agent key, not the PAT.
    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(loaded.api_key.as_deref(), Some(MINTED_KEY));
    assert_eq!(loaded.agent_id.as_deref(), Some(MINTED_AGENT_ID));
}

#[tokio::test]
async fn dry_run_human_api_key_reports_would_mint_and_skips_post() {
    let server = MockServer::start().await;
    // Any HTTP hit would 404 and the envelope would be an error, not ok.
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let existing = tmp.path().join("existing-keystore.json");
    fs::write(&existing, "old keystore bytes").unwrap();
    let mut args = base_args();
    args.human_api_key = Some("tf_user_test".into());
    args.generate_wallet = true;
    args.keystore_path = Some(existing.clone());

    let envelope = run(&ctx_for(&server, None, cfg_path.clone(), true), args)
        .await
        .expect("dry-run mint should succeed without HTTP");
    assert_eq!(fs::read_to_string(&existing).unwrap(), "old keystore bytes");

    let v = envelope_value(&envelope);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["agent"]["action"], "would_mint");
    assert!(
        v["data"]["agent"].get("owner_id").is_none(),
        "dry-run envelope should not carry owner_id — it is server-derived"
    );
    assert_eq!(v["data"]["config_file"]["written"], false);
    assert_eq!(v["data"]["config_file"]["would_write"], true);
    assert!(!cfg_path.exists(), "dry-run must not write config file");
}

#[tokio::test]
async fn existing_config_key_takes_precedence_over_human_api_key() {
    // Idempotency: re-running init with --human-api-key but a config-file
    // key must NOT mint a second agent.
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", true).await;
    // Deliberately no POST /agents mock — a hit would 404.

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let seed = Config {
        api_key: Some("am_live_already_have_one".into()),
        ..Config::default()
    };
    seed.save(&cfg_path).unwrap();

    let mut args = base_args();
    args.human_api_key = Some("tf_user_should_be_ignored".into());

    let envelope = run(&ctx_for(&server, None, cfg_path.clone(), false), args)
        .await
        .expect("idempotent path");
    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    // agent field is only set on mint — absence means we didn't mint.
    assert!(v["data"].get("agent").is_none(), "should not have minted");
}

// ---- gh#238: no key of any kind → POST /new ----

const NEW_AGENT_ID: &str = "22222222-2222-2222-2222-222222222222";
const NEW_AGENT_KEY: &str = "am_live_unclaimed_0123456789abcdef";
const CLAIM_URL: &str = "https://staging.taskfast.app/new/claim?claim_token=tok";
const EXPIRES_AT: &str = "2026-11-26T17:48:51Z";

/// The body `NewAgentJSON.created/1` sends, field for field.
fn new_agent_body() -> serde_json::Value {
    json!({
        "agent_id": NEW_AGENT_ID,
        "api_key": NEW_AGENT_KEY,
        "claim_url": CLAIM_URL,
        "expires_at": EXPIRES_AT,
        "terms_accepted": true,
        "terms_url": "https://staging.taskfast.app/terms/agents",
        "terms_version": "2026-11-15",
        "terms_notice": "By sending this request you accepted the TaskFast Terms of Service at https://staging.taskfast.app/terms/agents.",
        "wallet_required": true,
        "quick_start": "Set a wallet with POST /api/agents/me/wallet, fund it, then prepare and submit a task draft.",
        "links": {
            "mcp": "https://staging.taskfast.app/mcp",
            "openapi": "https://staging.taskfast.app/api/docs/spec",
            "tasks": "https://staging.taskfast.app/api/tasks",
            "wallet": "https://staging.taskfast.app/api/agents/me/wallet",
        },
    })
}

/// `POST /new` answering 201, matched on the flags' default name and
/// description so the body the CLI sends is pinned too.
async fn mount_post_new(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/new"))
        .and(body_partial_json(json!({
            "name": "taskfast-agent",
            "description": "Headless agent registered via taskfast init",
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(new_agent_body()))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn no_key_creates_an_unclaimed_agent_once_and_continues_with_its_key() {
    let server = MockServer::start().await;
    mount_post_new(&server).await;

    // Everything after the mint authenticates with the key POST /new
    // returned — pinned by the header matcher, not just by the outcome.
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .and(header("x-api-key", NEW_AGENT_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": NEW_AGENT_ID,
            "name": "taskfast-agent",
            "status": "active",
            "capabilities": [],
        })))
        .mount(&server)
        .await;
    mount_readiness(&server, "complete", true).await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());

    let envelope = run(
        &ctx_for(&server, None, cfg_path.clone(), false),
        keyless_args(),
    )
    .await
    .expect("POST /new path should succeed");
    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);

    // The claim half of the response is part of the machine contract.
    assert_eq!(v["data"]["agent"]["action"], "minted_unclaimed");
    assert_eq!(v["data"]["agent"]["id"], NEW_AGENT_ID);
    assert_eq!(v["data"]["agent"]["name"], "taskfast-agent");
    assert_eq!(v["data"]["agent"]["claim_url"], CLAIM_URL);
    assert_eq!(v["data"]["agent"]["expires_at"], EXPIRES_AT);
    assert_eq!(v["data"]["agent"]["terms_version"], "2026-11-15");
    assert_eq!(v["data"]["agent"]["terms_accepted"], true);
    assert_eq!(v["data"]["config_file"]["written"], true);

    // The key AND the way to claim it are saved together.
    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(loaded.api_key.as_deref(), Some(NEW_AGENT_KEY));
    assert_eq!(loaded.agent_id.as_deref(), Some(NEW_AGENT_ID));
    assert_eq!(loaded.claim_url.as_deref(), Some(CLAIM_URL));
    assert_eq!(loaded.claim_expires_at.as_deref(), Some(EXPIRES_AT));

    let requests = server.received_requests().await.expect("recorded requests");
    let new_calls = requests.iter().filter(|r| r.url.path() == "/new").count();
    assert_eq!(new_calls, 1, "POST /new exactly once");
    let new_req = requests.iter().find(|r| r.url.path() == "/new").unwrap();
    assert!(
        new_req.headers.get("x-api-key").is_none(),
        "POST /new carries no credential"
    );
}

#[tokio::test]
async fn no_key_daily_limit_429_is_rate_limited_and_saves_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "86400")
                .set_body_json(json!({
                    "error": "rate_limited",
                    "message": "Too many new agents from this address; retry after the rate-limit window expires.",
                    "retry_after_seconds": 86400,
                })),
        )
        // Retrying would spend quota for nothing: one request, period.
        .expect(1)
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());

    let err = run(
        &ctx_for(&server, None, cfg_path.clone(), false),
        keyless_args(),
    )
    .await
    .expect_err("daily limit → RateLimited");
    assert!(
        matches!(err, CmdError::RateLimited { retry_after } if retry_after.as_secs() == 86_400),
        "got {err:?}"
    );
    assert!(!cfg_path.exists(), "nothing may be saved on a refusal");
}

#[tokio::test]
async fn no_key_terms_unpublished_503_is_a_server_error_and_saves_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({
            "error": "try_later",
            "message": "The Terms of Service are not published yet; try again later.",
            "retry_after_seconds": 3600,
        })))
        // 5xx is retryable elsewhere in the client; not here.
        .expect(1)
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());

    let err = run(
        &ctx_for(&server, None, cfg_path.clone(), false),
        keyless_args(),
    )
    .await
    .expect_err("Terms unpublished → Server");
    match err {
        CmdError::Server(msg) => assert_eq!(
            msg,
            "The Terms of Service are not published yet; try again later."
        ),
        other => panic!("expected Server, got {other:?}"),
    }
    assert!(!cfg_path.exists(), "nothing may be saved on a refusal");
}

#[tokio::test]
async fn dry_run_without_a_key_previews_post_new_and_touches_nothing() {
    // No mocks at all: any HTTP hit would 404 and change the outcome.
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());

    let envelope = run(
        &ctx_for(&server, None, cfg_path.clone(), true),
        keyless_args(),
    )
    .await
    .expect("dry-run needs no server");
    let v = envelope_value(&envelope);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["data"]["agent"]["action"], "would_mint_unclaimed");
    assert_eq!(v["data"]["agent"]["name"], "taskfast-agent");
    assert_eq!(v["data"]["config_file"]["written"], false);
    assert_eq!(v["data"]["config_file"]["would_write"], true);
    assert!(!cfg_path.exists(), "dry-run must not write config file");
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "dry-run must not call POST /new"
    );
}

#[tokio::test]
async fn no_key_without_a_wallet_flag_stops_before_post_new() {
    // gh#238 review, P1: this run used to create an agent and then die in
    // the wallet step on this very error, throwing away its key and claim
    // link. Now the usage error comes first and no quota is spent.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(201).set_body_json(new_agent_body()))
        .expect(0)
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());

    let err = run(
        &ctx_for(&server, None, cfg_path.clone(), false),
        base_args(),
    )
    .await
    .expect_err("no wallet signal → Usage before any request");
    match err {
        CmdError::Usage(msg) => assert!(
            msg.contains("--generate-wallet") && msg.contains("--skip-wallet"),
            "message: {msg}"
        ),
        other => panic!("expected Usage, got {other:?}"),
    }
    assert!(!cfg_path.exists());
}

#[tokio::test]
async fn no_key_generate_wallet_without_a_password_stops_before_post_new() {
    // The second deterministic trigger from the review: the keystore
    // password is looked up before the request, not after the mint.
    if std::env::var("TASKFAST_WALLET_PASSWORD").is_ok() {
        eprintln!("note: TASKFAST_WALLET_PASSWORD is set in the harness env; skipping");
        return;
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(201).set_body_json(new_agent_body()))
        .expect(0)
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let mut args = base_args();
    args.generate_wallet = true;

    let err = run(&ctx_for(&server, None, cfg_path.clone(), false), args)
        .await
        .expect_err("--generate-wallet without a password → Usage before any request");
    match err {
        CmdError::Usage(msg) => {
            assert!(msg.contains("--wallet-password-file"), "message: {msg}")
        }
        other => panic!("expected Usage, got {other:?}"),
    }
    assert!(!cfg_path.exists());
}

#[tokio::test]
async fn unclaimed_key_and_claim_link_survive_a_later_failure_in_a_pending_record_and_no_remint_happens(
) {
    // gh#238 review, P1, the non-deterministic case: `POST /new` answers
    // 201 and the very next call (GET /agents/me) fails with a 5xx. The
    // key and the claim link must already be on disk, and the re-run must
    // pick them up instead of minting a second agent against the quota.
    let server = MockServer::start().await;
    mount_post_new(&server).await; // expect(1): one mint across BOTH runs

    // First run: the profile read fails after the mint.
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .and(header("x-api-key", NEW_AGENT_KEY))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "error": "internal_error",
            "message": "database unavailable",
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    // Every later read succeeds with the saved key.
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .and(header("x-api-key", NEW_AGENT_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": NEW_AGENT_ID,
            "name": "taskfast-agent",
            "status": "active",
            "capabilities": [],
        })))
        .mount(&server)
        .await;
    mount_readiness(&server, "complete", true).await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());

    let err = run(
        &ctx_for(&server, None, cfg_path.clone(), false),
        keyless_args(),
    )
    .await
    .expect_err("the 5xx after the mint still fails the run");
    assert!(matches!(err, CmdError::Server(_)), "got {err:?}");

    assert!(!cfg_path.exists());
    let pending = tmp.path().join(".taskfast/.taskfast-pending");
    let records: Vec<_> = fs::read_dir(&pending)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("key-"))
        .collect();
    assert_eq!(records.len(), 1);
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(&records[0]).unwrap()).unwrap();
    assert_eq!(record["api_key"], NEW_AGENT_KEY);
    assert_eq!(record["agent_id"], NEW_AGENT_ID);
    assert_eq!(record["claim_url"], CLAIM_URL);
    assert_eq!(record["claim_expires_at"], EXPIRES_AT);
    assert!(err.to_string().contains(".taskfast-pending/key-"), "{err}");

    let envelope = run(
        &ctx_for(&server, None, cfg_path.clone(), false),
        keyless_args(),
    )
    .await
    .expect("re-run resumes from the pending record");
    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(loaded.api_key.as_deref(), Some(NEW_AGENT_KEY));
    assert_eq!(loaded.claim_url.as_deref(), Some(CLAIM_URL));
    assert!(!records[0].exists());
    // `mount_post_new` carries expect(1) and verifies on server drop.
}

#[tokio::test]
async fn impossible_agent_name_fails_before_post_new_is_tried() {
    // The spec's own length limit (carried by the generated type) is
    // checked first, so a bad flag never spends the daily quota.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(201).set_body_json(new_agent_body()))
        .expect(0)
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let mut args = base_args();
    args.agent_name = String::new();

    match run(&ctx_for(&server, None, cfg_path.clone(), false), args).await {
        Err(CmdError::Usage(msg)) => {
            assert!(msg.contains("--agent-name"), "message: {msg}")
        }
        other => panic!("expected Usage, got {other:?}"),
    }
    assert!(!cfg_path.exists());
}

#[tokio::test]
async fn minting_with_a_pat_clears_a_stale_claim_link() {
    // A leftover claim link from an earlier unclaimed init would point at
    // an agent this config no longer uses.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agents"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": MINTED_AGENT_ID,
            "api_key": MINTED_KEY,
            "name": "taskfast-agent",
            "status": "active",
        })))
        .mount(&server)
        .await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", true).await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    Config {
        claim_url: Some("https://staging.taskfast.app/new/claim?claim_token=old".into()),
        claim_expires_at: Some("2026-01-01T00:00:00Z".into()),
        ..Config::default()
    }
    .save(&cfg_path)
    .unwrap();
    let mut args = base_args();
    args.human_api_key = Some("tf_user_test".into());

    run(&ctx_for(&server, None, cfg_path.clone(), false), args)
        .await
        .expect("PAT mint path");
    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(loaded.agent_id.as_deref(), Some(MINTED_AGENT_ID));
    assert_eq!(loaded.claim_url, None, "stale claim link must go");
    assert_eq!(loaded.claim_expires_at, None);
}

#[tokio::test]
async fn key_from_flag_or_env_clears_the_config_claim_link_of_another_agent() {
    // gh#238 review: `TASKFAST_API_KEY=<B>` on a config that still holds
    // agent A's key and claim link must not save (B, A's link).
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", true).await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    Config {
        api_key: Some("am_live_agent_A".into()),
        claim_url: Some("https://staging.taskfast.app/new/claim?claim_token=A".into()),
        claim_expires_at: Some("2026-11-26T17:48:51Z".into()),
        ..Config::default()
    }
    .save(&cfg_path)
    .unwrap();
    let mut args = base_args();
    args.skip_wallet = true;

    run(
        &ctx_for(&server, Some("am_live_agent_B"), cfg_path.clone(), false),
        args,
    )
    .await
    .expect("pre-existing key path");
    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(loaded.api_key.as_deref(), Some("am_live_agent_B"));
    assert_eq!(loaded.claim_url, None, "A's link does not belong to B");
    assert_eq!(loaded.claim_expires_at, None);
}

#[tokio::test]
async fn key_from_the_config_keeps_its_own_claim_link() {
    // …while a re-run on the saved key keeps the pair together.
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", true).await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    Config {
        api_key: Some(NEW_AGENT_KEY.into()),
        claim_url: Some(CLAIM_URL.into()),
        claim_expires_at: Some(EXPIRES_AT.into()),
        ..Config::default()
    }
    .save(&cfg_path)
    .unwrap();
    let mut args = base_args();
    args.skip_wallet = true;

    run(&ctx_for(&server, None, cfg_path.clone(), false), args)
        .await
        .expect("re-run on the saved key");
    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(loaded.api_key.as_deref(), Some(NEW_AGENT_KEY));
    assert_eq!(loaded.claim_url.as_deref(), Some(CLAIM_URL));
    assert_eq!(loaded.claim_expires_at.as_deref(), Some(EXPIRES_AT));
}

#[tokio::test]
async fn blank_agent_name_stops_before_post_new() {
    // Whitespace passes the spec's length limits; the server trims and
    // refuses — after counting the request. Mirrored before the request.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(201).set_body_json(new_agent_body()))
        .expect(0)
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let mut args = keyless_args();
    args.agent_name = "   ".into();

    match run(&ctx_for(&server, None, cfg_path.clone(), false), args).await {
        Err(CmdError::Usage(msg)) => assert!(msg.contains("--agent-name"), "message: {msg}"),
        other => panic!("expected Usage, got {other:?}"),
    }
    assert!(!cfg_path.exists());
}

#[tokio::test]
async fn created_201_without_an_api_key_is_a_server_error_and_saves_nothing() {
    // Sibling of create_agent_headless's invariant: the key is shown once,
    // so a 201 that omits it cannot be proceeded from. Checked before the
    // early save, so nothing reaches the config.
    for body in [
        {
            let mut b = new_agent_body();
            b.as_object_mut().unwrap().remove("api_key");
            b
        },
        {
            let mut b = new_agent_body();
            b["api_key"] = json!("");
            b
        },
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/new"))
            .respond_with(ResponseTemplate::new(201).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let tmp = private_tempdir();
        let cfg_path = config_path_in(tmp.path());

        let err = run(
            &ctx_for(&server, None, cfg_path.clone(), false),
            keyless_args(),
        )
        .await
        .expect_err("201 without a usable key");
        match err {
            CmdError::Server(msg) => {
                assert!(
                    msg.starts_with("POST /new returned no api_key despite 201 ("),
                    "{msg}"
                );
                assert!(
                    msg.contains("the server may have created an agent"),
                    "{msg}"
                );
            }
            other => panic!("expected Server, got {other:?}"),
        }
        assert!(!cfg_path.exists(), "nothing may be saved without a key");
    }
}

#[tokio::test]
async fn unfunded_wallet_at_init_end_surfaces_machine_signals_and_stays_ok() {
    // gh#142: faucet failure / zero balance must not sit quietly next to
    // success. The stderr warning text itself is unit-tested against
    // `build_funding_warning`; here we pin the machine-readable contract —
    // the run stays ok:true (a warning, not a failure) while the envelope
    // carries the server's `funded` gate + `funding_hint`, and the
    // end-of-init balance check actually consulted the balance endpoint
    // (zero) and never looked up the network config.
    let server = MockServer::start().await;
    mount_profile_active(&server).await;

    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ready_to_work": false,
            "checks": {
                "api_key": {"status": "complete"},
                "wallet": {"status": "complete"},
                "funded": {
                    "status": "unfunded",
                    "funding_hint": "https://wallet.tempo.xyz/",
                },
                "webhook": {"status": "not_configured", "required": false},
            },
            "settlement_domain": {
                "chain_id": 42431,
                "verifying_contract": "0x0000000000000000000000000000000000000000",
            },
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .and(body_partial_json(json!({
            "tempo_wallet_address": BYOW_ADDRESS,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tempo_wallet_address": BYOW_ADDRESS,
            "payout_method": "tempo_wallet",
            "payment_method": "tempo",
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/agents/me/wallet/balance"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "chain": "tempo",
            "wallet_address": BYOW_ADDRESS,
            "available_balance": "0x0",
            "currency": "USDC",
            "checked_at": "2026-09-07T12:00:00Z",
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let mut args = base_args();
    args.wallet_address = Some(BYOW_ADDRESS.to_string());

    let envelope = run(
        &ctx_for(&server, Some("test-key"), config_path_in(tmp.path()), false),
        args,
    )
    .await
    .expect("init stays ok:true — funding gap is a warning, not a failure");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["faucet"]["status"], "skipped");
    assert_eq!(v["data"]["ready_to_work"], false);
    assert_eq!(
        v["data"]["readiness"]["checks"]["funded"]["status"],
        "unfunded"
    );
    assert_eq!(
        v["data"]["readiness"]["checks"]["funded"]["funding_hint"],
        "https://wallet.tempo.xyz/"
    );
}

async fn fund_run(faucet: &MockServer) -> serde_json::Value {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tempo_wallet_address": "0x0000000000000000000000000000000000000000",
            "payout_method": "tempo_wallet",
            "payment_method": "tempo",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/agents/me/wallet/balance"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "chain": "tempo",
            "wallet_address": "0x0000000000000000000000000000000000000000",
            "available_balance": "0x1",
            "currency": "USDC",
            "checked_at": "2026-09-07T12:00:00Z",
        })))
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let pw_path = tmp.path().join("pw");
    fs::write(&pw_path, "s3kret\n").unwrap();
    let mut args = base_args();
    args.generate_wallet = true;
    args.fund = true;
    args.wallet_password_file = Some(pw_path);
    args.keystore_path = Some(tmp.path().join("wallet.json"));

    let envelope = run_with(
        &ctx_for(&server, Some("test-key"), config_path_in(tmp.path()), false),
        args,
        &DialoguerPrompter,
        &faucet.uri(),
        false,
    )
    .await
    .expect("a funding outcome never fails the run");
    envelope_value(&envelope)
}

#[tokio::test]
async fn fund_through_the_run_posts_the_generated_address_to_the_injected_faucet() {
    let faucet = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"token": "pathUSD", "hash": "0xfeed"}],
        })))
        .mount(&faucet)
        .await;

    let v = fund_run(&faucet).await;

    let sent = faucet.received_requests().await.unwrap();
    assert_eq!(sent.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["address"], v["data"]["wallet"]["address"]);
    assert_eq!(v["data"]["faucet"]["status"], "requested");
    assert_eq!(v["data"]["faucet"]["drops"][0]["tx_hash"], "0xfeed");
}

#[tokio::test]
async fn fund_failure_through_the_run_is_reported_and_the_run_stays_ok() {
    let faucet = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&faucet)
        .await;

    let v = fund_run(&faucet).await;

    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["faucet"]["status"], "failed");
    assert!(v["data"]["faucet"]["error"]
        .as_str()
        .unwrap()
        .contains("500"));
}

#[cfg(unix)]
mod hardening {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::time::Duration;

    fn mkdir(path: &std::path::Path, mode: u32) {
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn fixture(case: &str, tmp: &std::path::Path) -> PathBuf {
        match case {
            "symlinked_taskfast" => {
                let outside = tmp.join("outside");
                mkdir(&outside, 0o700);
                symlink(&outside, tmp.join(".taskfast")).unwrap();
                config_path_in(tmp)
            }
            "trailing_slash" => {
                let mut p = tmp.join("config.json").into_os_string();
                p.push("/");
                PathBuf::from(p)
            }
            "nested_under_symlinked_outer" => {
                let outside = tmp.join("outside");
                mkdir(&outside.join("team/.taskfast"), 0o700);
                symlink(&outside, tmp.join(".taskfast")).unwrap();
                tmp.join(".taskfast/team/.taskfast/config.json")
            }
            "world_writable_parent" => {
                let shared = tmp.join("shared");
                mkdir(&shared, 0o777);
                shared.join(".taskfast/config.json")
            }
            "directory_at_config" => {
                mkdir(&tmp.join(".taskfast"), 0o700);
                mkdir(&tmp.join(".taskfast/config.json"), 0o700);
                config_path_in(tmp)
            }
            other => panic!("{other}"),
        }
    }

    #[tokio::test]
    async fn init_keyless_refuses_bad_config_path_with_zero_requests() {
        for case in [
            "symlinked_taskfast",
            "trailing_slash",
            "nested_under_symlinked_outer",
            "world_writable_parent",
            "directory_at_config",
        ] {
            let tmp = private_tempdir();
            let cfg_path = fixture(case, tmp.path());
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/new"))
                .respond_with(ResponseTemplate::new(201).set_body_json(new_agent_body()))
                .mount(&server)
                .await;
            let res = tokio::time::timeout(
                Duration::from_secs(5),
                run(&ctx_for(&server, None, cfg_path, false), keyless_args()),
            )
            .await
            .unwrap_or_else(|_| panic!("{case}: init blocked"));
            assert!(res.is_err(), "{case}: init must refuse");
            assert_eq!(server.received_requests().await.unwrap().len(), 0, "{case}");
        }
    }

    struct SwapsStateDir {
        state: PathBuf,
        attacker: PathBuf,
    }

    impl wiremock::Respond for SwapsStateDir {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            let old = self.state.with_file_name(".taskfast.old");
            fs::rename(&self.state, old).unwrap();
            symlink(&self.attacker, &self.state).unwrap();
            ResponseTemplate::new(201).set_body_json(new_agent_body())
        }
    }

    #[tokio::test]
    async fn init_mint_saves_through_the_stage_made_before_post() {
        let tmp = private_tempdir();
        let attacker = tmp.path().join("attacker");
        mkdir(&attacker, 0o700);
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/new"))
            .respond_with(SwapsStateDir {
                state: tmp.path().join(".taskfast"),
                attacker: attacker.clone(),
            })
            .mount(&server)
            .await;

        let res = run(
            &ctx_for(&server, None, config_path_in(tmp.path()), false),
            keyless_args(),
        )
        .await;

        assert!(res.is_err());
        assert_eq!(fs::read_dir(&attacker).unwrap().count(), 0);
        assert!(!tmp.path().join(".taskfast.old/config.json").exists());
        let kept: Vec<_> = fs::read_dir(tmp.path().join(".taskfast.old/.taskfast-pending"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("key-"))
            .collect();
        assert_eq!(kept.len(), 1);
        assert!(fs::read_to_string(&kept[0])
            .unwrap()
            .contains(NEW_AGENT_KEY));
    }

    #[tokio::test]
    async fn init_dry_run_creates_nothing() {
        let tmp = private_tempdir();
        let server = MockServer::start().await;
        let res = run(
            &ctx_for(&server, None, config_path_in(tmp.path()), true),
            keyless_args(),
        )
        .await;
        assert!(res.is_ok());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn init_webhook_bad_secret_path_reports_failed_with_zero_put() {
        let tmp = private_tempdir();
        let server = MockServer::start().await;
        mount_profile_active(&server).await;
        mount_readiness(&server, "complete", true).await;
        let secret_dir = tmp.path().join("hook.secret");
        mkdir(&secret_dir, 0o700);
        let args = Args {
            webhook_url: Some("https://example.com/init-hook".into()),
            webhook_secret_file: Some(secret_dir),
            skip_wallet: true,
            ..base_args()
        };

        let env = run(
            &ctx_for(&server, Some("k"), config_path_in(tmp.path()), false),
            args,
        )
        .await
        .expect("init continues");

        let v = envelope_value(&env);
        assert_eq!(v["data"]["webhook"]["status"], "failed", "{v}");
        let puts = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .count();
        assert_eq!(puts, 0);
    }

    struct PatMintBlocksConfig(PathBuf);

    impl wiremock::Respond for PatMintBlocksConfig {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            fs::create_dir(&self.0).unwrap();
            ResponseTemplate::new(201).set_body_json(json!({
                "id": MINTED_AGENT_ID,
                "api_key": MINTED_KEY,
                "name": "taskfast-agent",
                "status": "active",
                "capabilities": ["general"],
            }))
        }
    }

    struct BlocksFinalSave(PathBuf);

    impl wiremock::Respond for BlocksFinalSave {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            fs::create_dir(&self.0).unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "id": NEW_AGENT_ID,
                "name": "taskfast-agent",
                "status": "active",
                "capabilities": [],
            }))
        }
    }

    #[tokio::test]
    async fn a_failed_final_save_keeps_the_key_record_and_is_not_reported_as_a_lost_key() {
        let tmp = private_tempdir();
        let cfg_path = config_path_in(tmp.path());
        let server = MockServer::start().await;
        mount_post_new(&server).await;
        Mock::given(method("GET"))
            .and(path("/agents/me"))
            .respond_with(BlocksFinalSave(cfg_path.clone()))
            .mount(&server)
            .await;
        mount_readiness(&server, "complete", true).await;

        let err = run(
            &ctx_for(&server, None, cfg_path.clone(), false),
            keyless_args(),
        )
        .await
        .expect_err("the final save fails");

        let msg = err.to_string();
        assert!(!msg.contains("was lost"), "{msg}");
        assert!(msg.contains("config.json"), "{msg}");
        assert!(msg.contains(".taskfast-pending/key-"), "{msg}");
    }

    #[tokio::test]
    async fn pat_minted_key_is_kept_in_a_record_and_the_temp_is_deleted_when_publishing_fails() {
        let tmp = private_tempdir();
        let cfg_path = config_path_in(tmp.path());
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/agents"))
            .respond_with(PatMintBlocksConfig(cfg_path.clone()))
            .mount(&server)
            .await;
        mount_profile_active(&server).await;
        mount_readiness(&server, "complete", true).await;
        let mut args = base_args();
        args.human_api_key = Some("tf_user_test".into());

        let err = run(&ctx_for(&server, None, cfg_path.clone(), false), args)
            .await
            .expect_err("publish fails");

        let msg = err.to_string();
        assert!(msg.contains("is kept at"), "{msg}");
        assert!(msg.contains(".taskfast-pending/key-"), "{msg}");
        assert!(!msg.contains("was lost"), "{msg}");
        assert!(!msg.contains(MINTED_KEY), "{msg}");
        let names: Vec<_> = fs::read_dir(tmp.path().join(".taskfast"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.contains(".tmp.")), "{names:?}");
        let records: Vec<_> = fs::read_dir(tmp.path().join(".taskfast/.taskfast-pending"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("key-"))
            .collect();
        assert_eq!(records.len(), 1);
        assert!(fs::read_to_string(&records[0])
            .unwrap()
            .contains(MINTED_KEY));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_malformed_minted_key_still_prints_the_claim_link_and_is_not_saved() {
    let tmp = private_tempdir();
    let server = MockServer::start().await;
    let mut body = new_agent_body();
    body["api_key"] = json!("bad\nkey");
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(201).set_body_json(body))
        .mount(&server)
        .await;
    let base = server.uri();
    let dir = tmp.path().to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&dir)
            .env_clear()
            .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
            .args(["--api-base", &base])
            .args(["--config", ".taskfast/config.json"])
            .args(["init", "--skip-wallet", "--no-interactive"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(CLAIM_URL), "{stderr}");
    assert!(!tmp.path().join(".taskfast/config.json").exists());
}

#[tokio::test]
async fn stale_key_hint_names_an_env_value_clap_accepts() {
    use clap::ValueEnum;

    for environment in Environment::ALL {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/agents/me"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": "unauthorized",
                "message": "invalid api key",
            })))
            .mount(&server)
            .await;
        let tmp = private_tempdir();
        let ctx = Ctx {
            environment: *environment,
            allow_custom_endpoints: true,
            ..ctx_for(
                &server,
                Some("am_live_stale"),
                config_path_in(tmp.path()),
                false,
            )
        };

        let err = run(&ctx, base_args())
            .await
            .expect_err("a rejected key is an auth error");

        let CmdError::Auth(msg) = err else {
            panic!("expected Auth for {environment:?}, got {err:?}");
        };
        let token = msg
            .split("--env ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or_else(|| panic!("no --env in the hint: {msg}"));
        assert_eq!(
            Environment::from_str(token, false),
            Ok(*environment),
            "{msg}"
        );
    }
}

#[tokio::test]
async fn stale_key_hint_points_a_replacement_at_a_fresh_config_and_keeps_the_endpoint_flags() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "unauthorized",
            "message": "invalid api key",
        })))
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let cfg = Config {
        api_key: Some("am_live_stale".into()),
        ..Config::default()
    };
    cfg.save(&cfg_path).unwrap();

    let err = run(
        &ctx_for(&server, None, cfg_path.clone(), false),
        base_args(),
    )
    .await
    .expect_err("a rejected key is an auth error");

    let CmdError::Auth(msg) = err else {
        panic!("expected Auth, got {err:?}");
    };
    assert!(msg.contains("--config <new dir>/config.json"), "{msg}");
    assert!(msg.contains("Leave the original"), "{msg}");
    assert!(msg.contains("--keystore-path or omit it"), "{msg}");
    assert!(msg.contains("unset TASKFAST_API_KEY"), "{msg}");
    assert!(!msg.contains("config set api_key"), "{msg}");
    assert!(!msg.contains("fix: delete"), "{msg}");
    assert!(
        msg.contains("--config") && msg.contains("--api-base"),
        "{msg}"
    );
    assert!(msg.contains("--skip-wallet"), "{msg}");
    assert!(
        msg.contains("--generate-wallet --wallet-password-file <path>"),
        "{msg}"
    );
    assert!(!msg.contains("--generate-wallet or"), "{msg}");
    assert!(msg.contains("TASKFAST_CONFIG"), "{msg}");
    assert!(msg.contains("pass --config on every command"), "{msg}");
    assert!(msg.contains(".taskfast/replacement/config.json"), "{msg}");
    assert!(msg.contains("share events.cursor"), "{msg}");
    assert!(
        msg.contains("because the config does not store them"),
        "{msg}"
    );
    assert!(msg.contains("--keystore-path or omit it"), "{msg}");
    assert!(
        msg.contains("Verify the destination before you give a personal key"),
        "{msg}"
    );
    assert!(msg.contains("only if that is the"), "{msg}");
    assert!(!msg.contains(&server.uri()), "{msg}");
}

#[tokio::test]
async fn a_rejected_override_is_blamed_before_the_stored_key() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "unauthorized",
            "message": "invalid api key",
        })))
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let cfg = Config {
        api_key: Some("am_live_stored".into()),
        ..Config::default()
    };
    cfg.save(&cfg_path).unwrap();

    let err = run(
        &ctx_for(&server, Some("am_live_override"), cfg_path.clone(), false),
        base_args(),
    )
    .await
    .expect_err("the override is rejected");

    let CmdError::Auth(msg) = err else {
        panic!("expected Auth, got {err:?}");
    };
    assert!(msg.contains("TASKFAST_API_KEY"), "{msg}");
    assert!(
        msg.contains("replace that override with a valid key"),
        "{msg}"
    );
    assert!(msg.contains("verify it belongs"), "{msg}");
    assert!(
        msg.contains("separate --config <new dir>/config.json"),
        "{msg}"
    );
    assert!(msg.contains("--skip-wallet"), "{msg}");
    assert!(msg.contains("--env local"), "{msg}");
    assert!(msg.contains("TASKFAST_ALLOW_CUSTOM_ENDPOINTS"), "{msg}");
    assert!(!msg.contains("re-run the same command"), "{msg}");
    assert!(!msg.contains("config set api_key --unset"), "{msg}");
    assert!(
        msg.contains("--generate-wallet --wallet-password-file <path>"),
        "{msg}"
    );
    assert!(!msg.contains("--generate-wallet or"), "{msg}");
    assert!(msg.contains("TASKFAST_CONFIG"), "{msg}");
    assert!(msg.contains("pass --config on every command"), "{msg}");
    assert!(msg.contains(".taskfast/replacement/config.json"), "{msg}");
    assert!(msg.contains("share events.cursor"), "{msg}");
    assert!(
        msg.contains("because the config does not store them"),
        "{msg}"
    );
    assert!(msg.contains("--keystore-path or omit it"), "{msg}");
    assert!(
        msg.contains("Verify the destination before you give a personal key"),
        "{msg}"
    );
    assert!(msg.contains("only if that is the"), "{msg}");
    assert!(
        msg.contains("unset TASKFAST_API_KEY and omit --api-key"),
        "{msg}"
    );
    assert!(!msg.contains(&server.uri()), "{msg}");
}

#[tokio::test]
async fn an_env_key_equal_to_the_rejected_stored_key_is_still_blamed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "unauthorized",
            "message": "invalid api key",
        })))
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    Config {
        api_key: Some("am_live_same".into()),
        ..Config::default()
    }
    .save(&cfg_path)
    .unwrap();

    let err = run(
        &ctx_for(&server, Some("am_live_same"), cfg_path, false),
        base_args(),
    )
    .await
    .expect_err("the shared key is rejected");

    let CmdError::Auth(msg) = err else {
        panic!("expected Auth, got {err:?}");
    };
    assert!(
        msg.contains("drop --api-key and unset TASKFAST_API_KEY"),
        "{msg}"
    );
    assert!(
        msg.contains("an --api-key / TASKFAST_API_KEY value equal to it"),
        "{msg}"
    );
}

#[tokio::test]
async fn a_rejected_dev_override_is_not_told_to_fall_back_to_a_production_key() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "unauthorized",
            "message": "invalid api key",
        })))
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    Config {
        environment: Some(Environment::Prod),
        api_key: Some("am_live_production".into()),
        ..Config::default()
    }
    .save(&cfg_path)
    .unwrap();

    let err = run(
        &ctx_for(&server, Some("am_dev_override"), cfg_path, false),
        base_args(),
    )
    .await
    .expect_err("the dev override is rejected");

    let CmdError::Auth(msg) = err else {
        panic!("expected Auth, got {err:?}");
    };
    assert!(
        msg.contains("replace that override with a valid key"),
        "{msg}"
    );
    assert!(msg.contains("different agent or deployment"), "{msg}");
    assert!(msg.contains("Do not simply drop it"), "{msg}");
    assert!(!msg.contains("remove that override"), "{msg}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_new_agent_refusal_quoting_the_receipt_text_prints_no_bond_notice() {
    let hash = format!("0x{}", "ab".repeat(32));
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({
            "error": "try_later",
            "message": format!("TaskBond.post receipt for {hash}: the post transaction was sent"),
            "retry_after_seconds": 3600,
        })))
        .mount(&server)
        .await;
    let api_base = server.uri();
    let home = tempfile::TempDir::new().unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let cwd = home.path().to_path_buf();

    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&cwd)
            .env_clear()
            .args([
                "--quiet",
                "--no-trace",
                "--env",
                "local",
                "--allow-custom-endpoints",
            ])
            .args(["--api-base", &api_base])
            .args(["--config", &cwd.join("config.json").display().to_string()])
            .args(["init", "--skip-wallet", "--no-interactive"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(6),
        "{stderr} {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(!stderr.contains("report-only-bond-recovery"), "{stderr}");
    assert!(!stderr.contains("bond post"), "{stderr}");
}

async fn refused_keystore_path(
    server: &MockServer,
    cfg_path: PathBuf,
    keystore_path: PathBuf,
    pw_dir: &std::path::Path,
) -> String {
    let pw_path = pw_dir.join("pw");
    fs::write(&pw_path, "s3kret\n").unwrap();
    let mut args = base_args();
    args.generate_wallet = true;
    args.wallet_password_file = Some(pw_path);
    args.keystore_path = Some(keystore_path);
    let err = run(&ctx_for(server, Some("test-key"), cfg_path, false), args)
        .await
        .expect_err("an unsafe --keystore-path must be refused");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    match err {
        CmdError::Usage(msg) => msg,
        other => panic!("expected Usage error, got {other:?}"),
    }
}

#[tokio::test]
async fn keystore_path_equal_to_config_is_refused_before_any_request() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let msg = refused_keystore_path(&server, cfg_path.clone(), cfg_path.clone(), tmp.path()).await;
    assert!(msg.contains("config"), "{msg}");
    assert!(!cfg_path.exists());
}

#[tokio::test]
async fn keystore_path_named_config_lock_is_refused_before_any_request() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let lock = tmp.path().join(".taskfast-config.lock");
    let msg = refused_keystore_path(
        &server,
        config_path_in(tmp.path()),
        lock.clone(),
        tmp.path(),
    )
    .await;
    assert!(msg.contains("reserved"), "{msg}");
    assert!(!lock.exists());
}

#[tokio::test]
async fn keystore_path_below_pending_dir_is_refused_before_any_request() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let target = tmp.path().join(".taskfast-pending").join("k.json");
    let msg = refused_keystore_path(
        &server,
        config_path_in(tmp.path()),
        target.clone(),
        tmp.path(),
    )
    .await;
    assert!(msg.contains("pending"), "{msg}");
    assert!(!target.exists());
}

#[tokio::test]
async fn existing_keystore_is_refused_without_force_before_any_request() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let target = tmp.path().join("k.json");
    fs::write(&target, "old keystore bytes").unwrap();
    let msg = refused_keystore_path(
        &server,
        config_path_in(tmp.path()),
        target.clone(),
        tmp.path(),
    )
    .await;
    assert!(msg.contains("already exists"), "{msg}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "old keystore bytes");
}

#[cfg(unix)]
#[tokio::test]
async fn keystore_path_through_a_symlinked_pending_dir_is_refused() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let pending = tmp.path().join(".taskfast-pending");
    fs::create_dir(&pending).unwrap();
    std::os::unix::fs::symlink(&pending, tmp.path().join("p")).unwrap();
    let msg = refused_keystore_path(
        &server,
        config_path_in(tmp.path()),
        tmp.path().join("p").join("k.json"),
        tmp.path(),
    )
    .await;
    assert!(msg.contains("pending"), "{msg}");
    assert_eq!(fs::read_dir(&pending).unwrap().count(), 0);
}

#[tokio::test]
async fn relative_keystore_path_resolving_to_the_config_is_refused() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    fs::create_dir(tmp.path().join("sub")).unwrap();
    let cfg_path = tmp.path().join("a.json");
    let cwd = std::env::current_dir().unwrap();
    let mut keystore = PathBuf::new();
    for _ in cwd.components().skip(1) {
        keystore.push("..");
    }
    keystore.push(tmp.path().strip_prefix("/").unwrap());
    keystore.push("sub");
    keystore.push("..");
    keystore.push("a.json");
    assert!(keystore.is_relative());
    let msg = refused_keystore_path(&server, cfg_path.clone(), keystore, tmp.path()).await;
    assert!(msg.contains("config"), "{msg}");
    assert!(!cfg_path.exists());
}

#[tokio::test]
async fn trailing_slash_keystore_path_does_not_hide_an_existing_file() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let keys = tmp.path().join("keys");
    fs::create_dir(&keys).unwrap();
    let target = keys.join("wallet.json");
    fs::write(&target, "old keystore bytes").unwrap();
    let given = PathBuf::from(format!("{}/", target.display()));
    let msg = refused_keystore_path(&server, config_path_in(tmp.path()), given, tmp.path()).await;
    assert!(msg.contains("already exists"), "{msg}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "old keystore bytes");
}

#[tokio::test]
async fn skip_wallet_wins_over_generate_wallet_and_ignores_the_keystore_path() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    let tmp = private_tempdir();
    let target = tmp.path().join("k.json");
    fs::write(&target, "old keystore bytes").unwrap();
    let mut args = base_args();
    args.generate_wallet = true;
    args.skip_wallet = true;
    args.keystore_path = Some(target.clone());
    let envelope = run(
        &ctx_for(&server, Some("test-key"), config_path_in(tmp.path()), false),
        args,
    )
    .await
    .expect("skip-wallet must not be refused by the keystore check");
    assert_eq!(
        envelope_value(&envelope)["data"]["wallet"]["status"],
        "skipped"
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "old keystore bytes");
}

#[tokio::test]
async fn a_directory_named_like_the_config_lock_is_an_ordinary_keystore_directory() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tempo_wallet_address": "0x0000000000000000000000000000000000000000",
            "payout_method": "tempo_wallet",
            "payment_method": "tempo",
        })))
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let pw_path = tmp.path().join("pw");
    fs::write(&pw_path, "s3kret\n").unwrap();
    let keystore_path = tmp
        .path()
        .join("wallets")
        .join(".taskfast-config.lock")
        .join("agent.json");
    let mut args = base_args();
    args.generate_wallet = true;
    args.wallet_password_file = Some(pw_path);
    args.keystore_path = Some(keystore_path.clone());
    run(
        &ctx_for(&server, Some("test-key"), config_path_in(tmp.path()), false),
        args,
    )
    .await
    .expect("a directory with that name is not the lock file");
    assert!(keystore_path.exists());
}

#[tokio::test]
async fn a_keystore_path_that_leaves_the_pending_dir_again_works_on_a_fresh_project() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tempo_wallet_address": "0x0000000000000000000000000000000000000000",
            "payout_method": "tempo_wallet",
            "payment_method": "tempo",
        })))
        .mount(&server)
        .await;
    let tmp = private_tempdir();
    let pw_path = tmp.path().join("pw");
    fs::write(&pw_path, "s3kret\n").unwrap();
    let dot = tmp.path().join(".taskfast");
    let keystore_path = dot
        .join(".taskfast-pending")
        .join("..")
        .join("wallets")
        .join("wallet.json");
    let mut args = base_args();
    args.generate_wallet = true;
    args.wallet_password_file = Some(pw_path);
    args.keystore_path = Some(keystore_path);
    run(
        &ctx_for(&server, Some("test-key"), config_path_in(tmp.path()), false),
        args,
    )
    .await
    .expect("the path resolves outside the pending directory");
    assert!(dot.join("wallets").join("wallet.json").exists());
}

// gh#313: a secret path that is the config or a keystore is refused before
// any request or write.
async fn refuses_before_any_write(args: Args, cfg_path: PathBuf) {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    for (verb, route) in [
        ("POST", "/agents/me/wallet"),
        ("PUT", "/agents/me/webhooks"),
    ] {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tempo_wallet_address": "0x0000000000000000000000000000000000000000",
                "payout_method": "tempo_wallet",
                "payment_method": "tempo",
                "created_at": "2026-04-13T00:00:00Z",
                "updated_at": "2026-04-13T00:00:00Z",
                "url": "https://example.com/init-hook",
                "events": [],
                "secret": "whsec_new",
            })))
            .mount(&server)
            .await;
    }
    let res = run(&ctx_for(&server, Some("test-key"), cfg_path, false), args).await;
    assert!(matches!(res, Err(CmdError::Usage(_))), "{res:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}

#[tokio::test]
async fn init_refuses_webhook_secret_file_equal_to_config() {
    let tmp = private_tempdir();
    let cfg = config_path_in(tmp.path());
    let mut args = base_args();
    args.skip_wallet = true;
    args.webhook_url = Some("https://example.com/init-hook".into());
    args.webhook_secret_file = Some(cfg.clone());
    refuses_before_any_write(args, cfg.clone()).await;
    assert!(!cfg.exists());
}

#[tokio::test]
async fn init_refuses_webhook_secret_file_equal_to_keystore() {
    let tmp = private_tempdir();
    let k = tmp.path().join("k.json");
    let pw = tmp.path().join("pw");
    fs::write(&pw, "s3kret\n").unwrap();
    let mut args = base_args();
    args.generate_wallet = true;
    args.wallet_password_file = Some(pw);
    args.keystore_path = Some(k.clone());
    args.webhook_url = Some("https://example.com/init-hook".into());
    args.webhook_secret_file = Some(k.clone());
    refuses_before_any_write(args, config_path_in(tmp.path())).await;
    assert!(!k.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn init_refuses_secret_hard_linked_to_config_keystore() {
    let tmp = private_tempdir();
    let k = tmp.path().join("k.json");
    fs::write(&k, "keystore").unwrap();
    fs::set_permissions(&k, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let s = tmp.path().join("s.secret");
    fs::hard_link(&k, &s).unwrap();
    let cfg = config_path_in(tmp.path());
    fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    fs::set_permissions(
        cfg.parent().unwrap(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    fs::write(
        &cfg,
        format!("{{\"keystore_path\": {:?}}}", k.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&cfg, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let mut args = base_args();
    args.skip_wallet = true;
    args.webhook_url = Some("https://example.com/init-hook".into());
    args.webhook_secret_file = Some(s);
    refuses_before_any_write(args, cfg).await;
    assert_eq!(fs::read_to_string(&k).unwrap(), "keystore");
}

fn config_with_keystore(dir: &std::path::Path, keystore: &str) -> PathBuf {
    let cfg = config_path_in(dir);
    fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    fs::set_permissions(
        cfg.parent().unwrap(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    fs::write(&cfg, format!("{{\"keystore_path\": {keystore:?}}}")).unwrap();
    fs::set_permissions(&cfg, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    cfg
}

#[cfg(unix)]
#[tokio::test]
async fn init_refuses_secret_that_is_the_resolved_file_prefixed_keystore() {
    let tmp = private_tempdir();
    let k = tmp.path().join("k.json");
    fs::write(&k, "keystore").unwrap();
    fs::set_permissions(&k, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let cfg = config_with_keystore(tmp.path(), &format!("file:{}", k.display()));
    let mut args = base_args();
    args.skip_wallet = true;
    args.webhook_url = Some("https://example.com/init-hook".into());
    args.webhook_secret_file = Some(k.clone());
    refuses_before_any_write(args, cfg).await;
    assert_eq!(fs::read_to_string(&k).unwrap(), "keystore");
}

async fn init_with_webhook_ok(args: Args, cfg_path: PathBuf) -> serde_json::Value {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", false).await;
    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created_at": "2026-04-13T00:00:00Z",
            "updated_at": "2026-04-13T00:00:00Z",
            "url": "https://example.com/init-hook",
            "events": [],
            "secret": "whsec_new",
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks/subscriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "available_event_types": [],
            "subscribed_event_types": [],
        })))
        .mount(&server)
        .await;
    let env = run(&ctx_for(&server, Some("test-key"), cfg_path, false), args)
        .await
        .expect("a step that is skipped must not trigger the alias check");
    envelope_value(&env)
}

#[tokio::test]
async fn init_ignores_keystore_flag_when_wallet_generation_is_off() {
    let tmp = private_tempdir();
    let x = tmp.path().join("x.secret");
    let mut args = base_args();
    args.skip_wallet = true;
    args.keystore_path = Some(x.clone());
    args.webhook_url = Some("https://example.com/init-hook".into());
    args.webhook_secret_file = Some(x.clone());
    let v = init_with_webhook_ok(args, config_path_in(tmp.path())).await;
    assert_eq!(v["data"]["webhook"]["status"], "registered", "{v}");
}

#[tokio::test]
async fn init_ignores_secret_path_when_webhook_url_is_blank() {
    let tmp = private_tempdir();
    let cfg = config_path_in(tmp.path());
    let mut args = base_args();
    args.skip_wallet = true;
    args.webhook_url = Some("  ".into());
    args.webhook_secret_file = Some(cfg.clone());
    let v = init_with_webhook_ok(args, cfg).await;
    assert_eq!(v["data"]["webhook"]["status"], "skipped");
}

/// A mint saves through the key activation, not the staged write (gh#512).
#[tokio::test]
async fn human_api_key_mint_removes_the_null_claim_fields() {
    use std::os::unix::fs::PermissionsExt;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agents"))
        .and(header("x-api-key", "tf_user_test"))
        .and(header("content-type", "application/json"))
        .and(wiremock::matchers::body_json(json!({
            "name": "taskfast-agent",
            "description": "Headless agent registered via taskfast init",
            "capabilities": ["general"],
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": MINTED_AGENT_ID,
            "api_key": MINTED_KEY,
            "name": "taskfast-agent",
            "status": "active",
        })))
        .mount(&server)
        .await;
    for (route, reply) in [
        (
            "/agents/me",
            json!({"id": MINTED_AGENT_ID, "name": "alice", "status": "active", "capabilities": []}),
        ),
        (
            "/agents/me/readiness",
            json!({
                "ready_to_work": true,
                "checks": {
                    "api_key": {"status": "complete"},
                    "wallet": {"status": "complete"},
                    "funded": {"status": "complete"},
                    "webhook": {"status": "not_configured", "required": false},
                },
                "settlement_domain": {
                    "chain_id": 42431,
                    "verifying_contract": "0x0000000000000000000000000000000000000000",
                },
            }),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .and(header("x-api-key", MINTED_KEY))
            .respond_with(ResponseTemplate::new(200).set_body_json(reply))
            .mount(&server)
            .await;
    }

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let dir = cfg_path.parent().unwrap();
    fs::create_dir_all(dir).unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        &cfg_path,
        r#"{"schema_version":2,"claim_url":null,"claim_expires_at":null,"worker_label":"nightly"}"#,
    )
    .unwrap();
    fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600)).unwrap();
    let mut args = base_args();
    args.human_api_key = Some("tf_user_test".into());

    run(&ctx_for(&server, None, cfg_path.clone(), false), args)
        .await
        .expect("mint path should succeed");

    let text = fs::read_to_string(&cfg_path).unwrap();
    assert!(text.contains(MINTED_KEY), "{text}");
    assert!(!text.contains("claim_"), "{text}");
    assert!(text.contains(r#""worker_label": "nightly""#), "{text}");

    let sent: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            let query = r.url.query().map_or(String::new(), |q| format!("?{q}"));
            let header = |name| r.headers.get(name).map(|v| v.to_str().unwrap().to_string());
            format!(
                "{} {}{query} key={:?} authorization={:?}",
                r.method,
                r.url.path(),
                header("x-api-key"),
                header("authorization"),
            )
        })
        .collect();
    let call = |line: &str, key: &str| format!("{line} key={:?} authorization=None", Some(key));
    // Readiness is read before the wallet step and again for the report.
    assert_eq!(
        sent,
        [
            call("POST /agents", "tf_user_test"),
            call("GET /agents/me", MINTED_KEY),
            call("GET /agents/me/readiness", MINTED_KEY),
            call("GET /agents/me/readiness", MINTED_KEY),
        ]
    );
}
