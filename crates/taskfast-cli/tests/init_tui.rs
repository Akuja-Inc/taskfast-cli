// SPDX-License-Identifier: MIT
//! End-to-end tests for the interactive `taskfast init` branch.
//!
//! Uses a scripted [`Prompter`] so the PAT / wallet-mode / address /
//! password inputs arrive deterministically, and wiremock to stand in
//! for the platform (`GET /users/me`, `POST /agents`, `GET /agents/me`,
//! `GET /agents/me/readiness`, `POST /agents/me/wallet`).

use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroize::Zeroizing;

use taskfast_agent::keystore::{self, KeySource};
use taskfast_cli::cmd::init::{run_with_prompter, Args};
use taskfast_cli::cmd::init_tui::{Prompter, WalletMode};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::config::Config;
use taskfast_cli::{Envelope, Environment};

mod common;
use common::private_tempdir;

const BYOW_ADDRESS: &str = "0xdEaDbEeF00000000000000000000000000000001";
const MINTED_AGENT_ID: &str = "11111111-2222-3333-4444-555555555555";
const MINTED_KEY: &str = "am_live_minted_tui_abcdef";

/// Scripted prompter. Each method returns the queued value for that
/// question type; `None` in a slot means the test didn't expect that
/// prompt to fire and panics with a clear message when it does.
struct MockPrompter {
    pat: Mutex<Option<Zeroizing<String>>>,
    pat_urls: Mutex<Vec<String>>,
    wallet_mode: Mutex<Option<WalletMode>>,
    wallet_address: Mutex<Option<String>>,
    wallet_password: Mutex<Option<Zeroizing<String>>>,
}

impl MockPrompter {
    fn new() -> Self {
        Self {
            pat: Mutex::new(None),
            pat_urls: Mutex::new(Vec::new()),
            wallet_mode: Mutex::new(None),
            wallet_address: Mutex::new(None),
            wallet_password: Mutex::new(None),
        }
    }

    fn with_pat(self, v: &str) -> Self {
        *self.pat.lock().unwrap() = Some(Zeroizing::new(v.into()));
        self
    }

    fn with_wallet_mode(self, m: WalletMode) -> Self {
        *self.wallet_mode.lock().unwrap() = Some(m);
        self
    }

    fn with_wallet_address(self, a: &str) -> Self {
        *self.wallet_address.lock().unwrap() = Some(a.into());
        self
    }

    fn with_wallet_password(self, p: &str) -> Self {
        *self.wallet_password.lock().unwrap() = Some(Zeroizing::new(p.into()));
        self
    }

    fn take<T>(slot: &Mutex<Option<T>>, kind: &str) -> io::Result<T> {
        slot.lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::other(format!("unexpected {kind} prompt")))
    }
}

impl Prompter for MockPrompter {
    fn pat(&self, accounts_url: &str) -> io::Result<Zeroizing<String>> {
        self.pat_urls.lock().unwrap().push(accounts_url.to_string());
        Self::take(&self.pat, "PAT")
    }

    fn wallet_mode(&self) -> io::Result<WalletMode> {
        self.wallet_mode
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::other("unexpected wallet_mode prompt"))
    }

    fn wallet_address(&self) -> io::Result<String> {
        Self::take(&self.wallet_address, "wallet_address")
    }

    fn wallet_password(&self) -> io::Result<Zeroizing<String>> {
        Self::take(&self.wallet_password, "wallet_password")
    }
}

fn ctx_for(server: &MockServer, config_path: PathBuf) -> Ctx {
    Ctx {
        api_key: None,
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path,
        dry_run: false,
        quiet: true,
        ..Default::default()
    }
}

fn config_path_in(dir: &std::path::Path) -> PathBuf {
    dir.join(".taskfast").join("config.json")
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
        no_interactive: false,
    }
}

fn envelope_value(envelope: &Envelope) -> serde_json::Value {
    serde_json::to_value(envelope).expect("serialize envelope")
}

async fn mount_users_me(server: &MockServer, name: &str, email: &str) {
    Mock::given(method("GET"))
        .and(path("/users/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": name,
            "email": email,
        })))
        .mount(server)
        .await;
}

async fn mount_users_me_404(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/users/me"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": "not_found",
            "message": "endpoint not deployed",
        })))
        .mount(server)
        .await;
}

async fn mount_post_agents(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/agents"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": MINTED_AGENT_ID,
            "api_key": MINTED_KEY,
            "name": "taskfast-agent",
            "status": "active",
        })))
        .mount(server)
        .await;
}

async fn mount_profile_active(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": MINTED_AGENT_ID,
            "name": "taskfast-agent",
            "status": "active",
            "capabilities": ["general"],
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

async fn mount_post_wallet(server: &MockServer, address: &str) {
    // Registration carries no readiness claim (server gh#1172); the
    // readiness mock above owns the ready_to_work field.
    Mock::given(method("POST"))
        .and(path("/agents/me/wallet"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tempo_wallet_address": address,
            "payout_method": "tempo_wallet",
            "payment_method": "tempo",
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn interactive_byow_path_mints_and_registers_wallet() {
    let server = MockServer::start().await;
    mount_users_me(&server, "Alice Smith", "alice@example.com").await;
    mount_post_agents(&server).await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "not_configured", false).await;
    mount_post_wallet(&server, BYOW_ADDRESS).await;
    // gh#238: a person with a PAT at the prompt gets the claimed kind of
    // agent — the no-credential route is never touched.
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "agent_id": "22222222-2222-2222-2222-222222222222",
            "api_key": "am_live_should_not_exist",
            "claim_url": "https://staging.taskfast.app/new/claim?claim_token=x",
            "expires_at": "2026-11-26T17:48:51Z",
        })))
        .expect(0)
        .mount(&server)
        .await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let prompter = MockPrompter::new()
        .with_pat("tf_user_interactive_abc")
        .with_wallet_mode(WalletMode::Byow)
        .with_wallet_address(BYOW_ADDRESS);

    let envelope = run_with_prompter(
        &ctx_for(&server, cfg_path.clone()),
        base_args(),
        &prompter,
        true,
    )
    .await
    .expect("interactive BYOW path should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["agent"]["action"], "minted");
    assert_eq!(v["data"]["agent"]["id"], MINTED_AGENT_ID);
    assert_eq!(v["data"]["wallet"]["status"], "byo_registered");
    assert_eq!(v["data"]["wallet"]["address"], BYOW_ADDRESS);

    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(loaded.api_key.as_deref(), Some(MINTED_KEY));
    assert_eq!(loaded.wallet_address.as_deref(), Some(BYOW_ADDRESS));
}

#[tokio::test]
async fn interactive_skip_wallet_records_skipped_outcome() {
    let server = MockServer::start().await;
    mount_users_me(&server, "Bob", "bob@example.com").await;
    mount_post_agents(&server).await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "not_configured", false).await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let prompter = MockPrompter::new()
        .with_pat("tf_user_skipper")
        .with_wallet_mode(WalletMode::Skip);

    let envelope = run_with_prompter(
        &ctx_for(&server, cfg_path.clone()),
        base_args(),
        &prompter,
        true,
    )
    .await
    .expect("skip-wallet path should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["wallet"]["status"], "skipped");
    assert!(
        v["data"]["wallet"].get("address").is_none(),
        "skip path must not surface an address"
    );
}

#[tokio::test]
async fn interactive_users_me_404_falls_back_to_neutral_greeting() {
    // Greeting must not be load-bearing — if the server has no /users/me
    // endpoint yet, init still proceeds through mint + wallet.
    let server = MockServer::start().await;
    mount_users_me_404(&server).await;
    mount_post_agents(&server).await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "not_configured", false).await;
    mount_post_wallet(&server, BYOW_ADDRESS).await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let prompter = MockPrompter::new()
        .with_pat("tf_user_old_server")
        .with_wallet_mode(WalletMode::Byow)
        .with_wallet_address(BYOW_ADDRESS);

    let envelope = run_with_prompter(
        &ctx_for(&server, cfg_path.clone()),
        base_args(),
        &prompter,
        true,
    )
    .await
    .expect("404 on /users/me must not abort init");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["agent"]["action"], "minted");
}

#[tokio::test]
async fn non_interactive_no_key_falls_through_to_post_new() {
    // With no api_key, no PAT and `interactive` forced off (this drives
    // `run_with_prompter` directly, so the `--no-interactive` flag and the
    // TTY check in `run()` are not what is under test), init goes to the
    // no-credential route (gh#238) instead of prompting. `/new` is mounted
    // to answer the 404 of a deployment with the switch off, so the run
    // ends on the error a keyless init always had, after exactly one
    // `POST /new`.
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
    let prompter = MockPrompter::new(); // empty — panics if touched
                                        // A wallet signal, as the preflight now demands before `POST /new`.
    let args = Args {
        skip_wallet: true,
        ..base_args()
    };

    let err = run_with_prompter(&ctx_for(&server, cfg_path.clone()), args, &prompter, false)
        .await
        .expect_err("non-interactive + no key + route off must error");

    assert!(
        matches!(err, CmdError::MissingApiKey),
        "expected MissingApiKey, got {err:?}"
    );
    assert!(!cfg_path.exists(), "nothing may be saved on a refusal");
    assert!(
        prompter.pat_urls.lock().unwrap().is_empty(),
        "no PAT prompt and no link on the non-interactive path"
    );
}

#[test]
fn prompted_secret_debug_hides_the_value() {
    let prompter = MockPrompter::new()
        .with_pat("tf_user_s3kret")
        .with_wallet_password("s3kret-prompt");
    let pat = prompter.pat("").unwrap();
    let password = prompter.wallet_password().unwrap();
    assert!(!format!("{pat:?}").contains("tf_user_s3kret"));
    assert!(!format!("{password:?}").contains("s3kret-prompt"));
}

#[tokio::test]
async fn interactive_generate_wallet_uses_prompted_password() {
    // Generate path must pick up the prompted password (the only route
    // that doesn't require a file or env var). Keystore write + wallet
    // register both land.
    let server = MockServer::start().await;
    mount_users_me(&server, "Gen", "gen@example.com").await;
    mount_post_agents(&server).await;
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
    let cfg_path = config_path_in(tmp.path());
    let keystore_path = tmp.path().join("wallet.json");

    let mut args = base_args();
    args.keystore_path = Some(keystore_path.clone());

    let prompter = MockPrompter::new()
        .with_pat("tf_user_gen")
        .with_wallet_mode(WalletMode::Generate)
        .with_wallet_password("s3kret-prompt");

    let envelope = run_with_prompter(&ctx_for(&server, cfg_path.clone()), args, &prompter, true)
        .await
        .expect("generate path should succeed");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["wallet"]["status"], "generated");
    assert!(keystore_path.exists(), "keystore must be written");
    let source = KeySource::File {
        path: keystore_path,
    };
    keystore::load(&source, "s3kret-prompt").expect("prompted password must decrypt the keystore");
    assert!(keystore::load(&source, "wrong-password").is_err());
}

#[tokio::test]
async fn interactive_empty_pat_is_rejected_before_any_mint_request() {
    let server = MockServer::start().await;
    mount_post_agents(&server).await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let mut args = base_args();
    args.skip_wallet = true;
    let prompter = MockPrompter::new().with_pat("");

    let err = run_with_prompter(&ctx_for(&server, cfg_path), args, &prompter, true)
        .await
        .expect_err("an empty PAT must not mint");
    assert!(err.to_string().contains("PAT is empty"), "{err}");
    let sent = server.received_requests().await.unwrap();
    assert!(
        sent.iter().all(|r| r.url.path() != "/agents"),
        "no mint request: {sent:?}"
    );
}

#[tokio::test]
async fn interactive_skipped_when_api_key_already_in_ctx() {
    // Idempotent re-init: ctx already carries an agent key, so even
    // though interactive=true, neither the PAT nor the wallet-mode
    // prompt should fire. The MockPrompter has no queued values — any
    // accidental prompt call would error.
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", true).await;

    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let ctx = Ctx {
        api_key: Some(MINTED_KEY.into()),
        ..ctx_for(&server, cfg_path.clone())
    };
    let prompter = MockPrompter::new();

    let envelope = run_with_prompter(&ctx, base_args(), &prompter, true)
        .await
        .expect("pre-existing key path must not prompt");

    let v = envelope_value(&envelope);
    assert_eq!(v["ok"], true);
    // Wallet already complete on server + no flag + interactive gate
    // would normally prompt; but the guard only prompts on FRESH key
    // resolution, not when ctx supplied one. Confirm status.
    assert_eq!(v["data"]["wallet"]["status"], "already_configured");
}

#[tokio::test]
async fn interactive_custom_api_base_prints_no_pat_link() {
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let ctx = Ctx {
        api_key: None,
        environment: Environment::Local,
        api_base: Some("http://user:secret@127.0.0.1:1/dummy-route-token".into()),
        config_path: cfg_path,
        allow_custom_endpoints: true,
        quiet: true,
        ..Default::default()
    };
    let prompter = MockPrompter::new();

    let err = run_with_prompter(&ctx, base_args(), &prompter, true)
        .await
        .expect_err("the scripted prompter has no PAT queued");

    assert_eq!(*prompter.pat_urls.lock().unwrap(), vec![String::new()]);
    let msg = format!("{err:?}");
    assert!(
        !msg.contains("secret") && !msg.contains("dummy-route-token"),
        "{msg}"
    );
}

#[tokio::test]
async fn interactive_fixed_environment_keeps_its_pat_link() {
    let tmp = private_tempdir();
    let ctx = Ctx {
        api_key: None,
        environment: Environment::Prod,
        api_base: None,
        config_path: config_path_in(tmp.path()),
        quiet: true,
        ..Default::default()
    };
    let prompter = MockPrompter::new();

    run_with_prompter(&ctx, base_args(), &prompter, true)
        .await
        .expect_err("the scripted prompter has no PAT queued");

    assert_eq!(
        *prompter.pat_urls.lock().unwrap(),
        vec!["https://taskfast.app/accounts#personal-api-key".to_string()]
    );
}

#[tokio::test]
async fn interactive_rerun_with_a_wallet_ignores_a_keystore_path_naming_the_wallet_file() {
    let server = MockServer::start().await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "complete", true).await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    let keystore = tmp.path().join("wallet.json");
    std::fs::write(&keystore, "existing wallet bytes").unwrap();
    let ctx = Ctx {
        api_key: Some(MINTED_KEY.into()),
        ..ctx_for(&server, cfg_path.clone())
    };
    let mut args = base_args();
    args.keystore_path = Some(keystore.clone());
    let envelope = run_with_prompter(&ctx, args, &MockPrompter::new(), true)
        .await
        .expect("a rerun that writes no wallet must not be refused");
    assert_eq!(
        envelope_value(&envelope)["data"]["wallet"]["status"],
        "already_configured"
    );
    assert_eq!(
        std::fs::read_to_string(&keystore).unwrap(),
        "existing wallet bytes"
    );
}

#[tokio::test]
async fn interactive_generate_choice_with_an_existing_keystore_is_refused_before_any_request() {
    let server = MockServer::start().await;
    mount_users_me(&server, "Gen", "gen@example.com").await;
    mount_post_agents(&server).await;
    let tmp = private_tempdir();
    let keystore = tmp.path().join("wallet.json");
    std::fs::write(&keystore, "existing wallet bytes").unwrap();
    let mut args = base_args();
    args.keystore_path = Some(keystore.clone());
    let prompter = MockPrompter::new()
        .with_pat("tf_user_gen")
        .with_wallet_mode(WalletMode::Generate)
        .with_wallet_password("s3kret-prompt");
    let err = run_with_prompter(
        &ctx_for(&server, config_path_in(tmp.path())),
        args,
        &prompter,
        true,
    )
    .await
    .expect_err("an existing keystore must be refused after the Generate choice");
    assert!(matches!(err, CmdError::Usage(_)), "{err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert_eq!(
        std::fs::read_to_string(&keystore).unwrap(),
        "existing wallet bytes"
    );
}

#[tokio::test]
async fn interactive_skip_choice_ignores_a_keystore_path_naming_an_existing_file() {
    let server = MockServer::start().await;
    mount_users_me(&server, "Gen", "gen@example.com").await;
    mount_post_agents(&server).await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "missing", false).await;
    let tmp = private_tempdir();
    let keystore = tmp.path().join("wallet.json");
    std::fs::write(&keystore, "existing wallet bytes").unwrap();
    let mut args = base_args();
    args.keystore_path = Some(keystore.clone());
    let prompter = MockPrompter::new()
        .with_pat("tf_user_gen")
        .with_wallet_mode(WalletMode::Skip);
    run_with_prompter(
        &ctx_for(&server, config_path_in(tmp.path())),
        args,
        &prompter,
        true,
    )
    .await
    .expect("choosing Skip must not be refused by the keystore check");
    assert_eq!(
        std::fs::read_to_string(&keystore).unwrap(),
        "existing wallet bytes"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn interactive_retry_with_a_keystore_path_naming_the_config_still_names_the_kept_record() {
    use std::os::unix::fs::PermissionsExt;
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let config = config_path_in(tmp.path());
    let state = config.parent().unwrap().to_path_buf();
    let pending = state.join(".taskfast-pending");
    std::fs::create_dir_all(&pending).unwrap();
    for dir in [&state, &pending] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(pending.join(".gitignore"), "*\n").unwrap();
    std::fs::set_permissions(
        pending.join(".gitignore"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let record = pending.join(format!("key-{}.json", "01".repeat(16)));
    let body = json!({
        "kind": "key", "config": "config.json", "config_hex": hex::encode("config.json"),
        "created": 1, "api_key": MINTED_KEY, "agent_id": MINTED_AGENT_ID,
        "claim_url": null, "claim_expires_at": null,
        "endpoint": hex::encode(alloy_primitives::keccak256(server.uri().as_bytes())),
        "mint": "pat",
    });
    std::fs::write(&record, serde_json::to_vec(&body).unwrap()).unwrap();
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut args = base_args();
    args.keystore_path = Some(config.clone());
    let prompter = MockPrompter::new()
        .with_wallet_mode(WalletMode::Generate)
        .with_wallet_password("s3kret-prompt");

    let err = run_with_prompter(&ctx_for(&server, config), args, &prompter, true)
        .await
        .expect_err("a keystore path naming the config is refused");

    let shown = std::fs::canonicalize(&record)
        .unwrap()
        .display()
        .to_string();
    assert!(err.to_string().contains(&shown), "{err}");
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert!(record.exists());
}

async fn refuses_saved_keystore_form_before_any_prompt(saved: &str, dest: &str) {
    let server = MockServer::start().await;
    mount_users_me(&server, "Alice", "alice@example.com").await;
    mount_post_agents(&server).await;
    mount_profile_active(&server).await;
    mount_readiness(&server, "not_configured", false).await;
    mount_post_wallet(&server, BYOW_ADDRESS).await;
    let tmp = private_tempdir();
    let cfg_path = config_path_in(tmp.path());
    std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    std::fs::write(&cfg_path, format!("{{\"keystore_path\": {saved:?}}}")).unwrap();
    for (p, mode) in [
        (cfg_path.parent().unwrap(), 0o700),
        (cfg_path.as_path(), 0o600),
    ] {
        std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
    }
    let mut args = base_args();
    args.keystore_path = Some(PathBuf::from(dest));
    args.webhook_url = Some("https://example.com/init-hook".into());
    args.webhook_secret_file = Some(PathBuf::from(dest));
    let prompter = MockPrompter::new()
        .with_pat("tf_user_interactive_abc")
        .with_wallet_mode(WalletMode::Generate)
        .with_wallet_password("s3kret");
    let res = run_with_prompter(&ctx_for(&server, cfg_path), args, &prompter, true).await;
    match res {
        Err(CmdError::Usage(msg)) => assert!(msg.contains("name the same file"), "{msg}"),
        other => panic!("expected a same-file refusal, got {other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert!(prompter.wallet_mode.lock().unwrap().is_some());
    assert!(!std::path::Path::new(dest).exists());
}

#[tokio::test]
async fn interactive_generate_refuses_secret_at_the_literal_saved_keystore_path() {
    let tmp = private_tempdir();
    let literal = format!("file:{}/keys/wallet.json", tmp.path().display());
    refuses_saved_keystore_form_before_any_prompt(&literal, &literal).await;
}

#[tokio::test]
async fn interactive_generate_refuses_secret_at_the_stripped_saved_keystore_path() {
    let tmp = private_tempdir();
    let stripped = format!("{}/keys/wallet.json", tmp.path().display());
    refuses_saved_keystore_form_before_any_prompt(&format!("file:{stripped}"), &stripped).await;
}
