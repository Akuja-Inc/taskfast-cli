// SPDX-License-Identifier: MIT
//! A saved keystore path that starts with `file:` can name a file with that
//! literal name or the path behind the prefix. These tests run in their own
//! process because they change the working directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::init::{run, Args};
use taskfast_cli::cmd::webhook::{self, Command, RegisterArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::Environment;

mod common;
use common::private_tempdir;

struct PrivateCwd {
    _lock: MutexGuard<'static, ()>,
    dir: tempfile::TempDir,
}

impl PrivateCwd {
    fn enter() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = private_tempdir();
        std::env::set_current_dir(dir.path()).unwrap();
        Self { _lock: lock, dir }
    }
}

fn ctx_for(server: &MockServer, config_path: PathBuf, dry_run: bool) -> Ctx {
    Ctx {
        api_key: Some("test-key".into()),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path,
        dry_run,
        quiet: true,
        ..Default::default()
    }
}

fn save_keystore(cfg: &Path, keystore: &str) {
    fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    fs::write(cfg, format!("{{\"keystore_path\": {keystore:?}}}")).unwrap();
    for (p, mode) in [(cfg.parent().unwrap(), 0o700), (cfg, 0o600)] {
        fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
    }
}

async fn init_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "00000000-0000-0000-0000-000000000042",
            "name": "alice",
            "status": "active",
            "capabilities": ["coding"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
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
        })))
        .mount(&server)
        .await;
    server
}

fn init_args(secret: &Path) -> Args {
    Args {
        wallet_address: None,
        generate_wallet: false,
        wallet_password_file: None,
        keystore_path: None,
        skip_wallet: true,
        fund: false,
        human_api_key: None,
        agent_name: "taskfast-agent".into(),
        agent_description: "Headless agent registered via taskfast init".into(),
        agent_capabilities: Vec::new(),
        webhook_url: Some("https://example.com/init-hook".into()),
        webhook_secret_file: Some(secret.to_path_buf()),
        webhook_events: Vec::new(),
        no_default_events: false,
        no_interactive: true,
    }
}

fn register(secret: &Path) -> Command {
    Command::Register(RegisterArgs {
        url: "https://example.com/hook".into(),
        secret_file: Some(secret.to_path_buf()),
        events: Vec::new(),
    })
}

async fn init_result(
    cwd: &PrivateCwd,
    keystore: &str,
    secret: &Path,
    dry_run: bool,
) -> (Result<taskfast_cli::Envelope, CmdError>, usize) {
    let cfg = cwd.dir.path().join("cfg").join("config.json");
    save_keystore(&cfg, keystore);
    let server = init_server().await;
    let res = run(&ctx_for(&server, cfg, dry_run), init_args(secret)).await;
    (res, server.received_requests().await.unwrap().len())
}

async fn register_result(
    cwd: &PrivateCwd,
    keystore: &str,
    secret: &Path,
    dry_run: bool,
) -> Result<taskfast_cli::Envelope, CmdError> {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created_at": "2026-04-13T00:00:00Z",
            "updated_at": "2026-04-13T00:00:00Z",
            "url": "https://example.com/hook",
            "events": [],
            "secret": "whsec_new",
        })))
        .mount(&server)
        .await;
    let ctx = Ctx {
        keystore_path: Some(keystore.into()),
        ..ctx_for(&server, cwd.dir.path().join("config.json"), dry_run)
    };
    webhook::run(&ctx, register(secret)).await
}

fn literal_wallet() -> PathBuf {
    fs::create_dir_all("file:keys").unwrap();
    let wallet = PathBuf::from("file:keys/wallet.json");
    fs::write(&wallet, "keystore").unwrap();
    for (p, mode) in [("file:keys", 0o700), ("file:keys/wallet.json", 0o600)] {
        fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
    }
    wallet
}

#[tokio::test]
async fn init_accepts_a_secret_named_differently_from_both_saved_keystore_forms() {
    let cwd = PrivateCwd::enter();
    let (res, _) = init_result(&cwd, "file:wallet.json", Path::new("wallet.secret"), true).await;
    assert!(res.is_ok(), "{res:?}");
}

#[tokio::test]
async fn init_refuses_secret_over_an_existing_literal_file_prefixed_keystore() {
    let cwd = PrivateCwd::enter();
    let wallet = literal_wallet();
    let (res, requests) = init_result(&cwd, "file:keys/wallet.json", &wallet, false).await;
    assert!(matches!(res, Err(CmdError::Usage(_))), "{res:?}");
    assert_eq!(requests, 0);
    assert_eq!(fs::read_to_string(&wallet).unwrap(), "keystore");
}

#[tokio::test]
async fn register_accepts_a_secret_named_differently_from_both_saved_keystore_forms() {
    let cwd = PrivateCwd::enter();
    let res = register_result(&cwd, "file:wallet.json", Path::new("wallet.secret"), true).await;
    assert!(res.is_ok(), "{res:?}");
}

#[tokio::test]
async fn register_refuses_secret_over_an_existing_literal_file_prefixed_keystore() {
    let cwd = PrivateCwd::enter();
    let wallet = literal_wallet();
    let res = register_result(&cwd, "file:keys/wallet.json", &wallet, false).await;
    assert!(matches!(res, Err(CmdError::Usage(_))), "{res:?}");
    assert_eq!(fs::read_to_string(&wallet).unwrap(), "keystore");
}

#[tokio::test]
async fn init_refuses_a_missing_literal_saved_keystore_path() {
    let cwd = PrivateCwd::enter();
    let (res, requests) = init_result(
        &cwd,
        "file:wallet.json",
        Path::new("file:wallet.json"),
        false,
    )
    .await;
    assert!(matches!(res, Err(CmdError::Usage(_))), "{res:?}");
    assert_eq!(requests, 0);
    assert!(!Path::new("file:wallet.json").exists());
}

#[tokio::test]
async fn register_refuses_a_missing_literal_saved_keystore_path() {
    let cwd = PrivateCwd::enter();
    let res = register_result(
        &cwd,
        "file:wallet.json",
        Path::new("file:wallet.json"),
        false,
    )
    .await;
    assert!(matches!(res, Err(CmdError::Usage(_))), "{res:?}");
    assert!(!Path::new("file:wallet.json").exists());
}
