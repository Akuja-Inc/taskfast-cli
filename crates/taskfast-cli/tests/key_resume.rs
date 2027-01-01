// SPDX-License-Identifier: MIT
//! Resuming and retiring a pending agent key record.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use taskfast_cli::cmd::config::{self, Command as ConfigCommand, SetArgs};
use taskfast_cli::cmd::init::{self, Args};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::Environment;

mod common;
use common::private_tempdir;

const KEY: &str = "am_live_resumed_0123456789abcdef";
const MINTED_KEY: &str = "am_live_unclaimed_0123456789abcdef";
const CLAIM_URL: &str = "https://staging.taskfast.app/new/claim?claim_token=tok";

struct Fixture {
    tmp: tempfile::TempDir,
    root: PathBuf,
    server: MockServer,
}

impl Fixture {
    async fn new() -> Self {
        Self::at("state", 0o700).await
    }

    async fn at(dir: &str, mode: u32) -> Self {
        let tmp = private_tempdir();
        let root = tmp.path().join(dir);
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(mode)).unwrap();
        let server = MockServer::start().await;
        Self { tmp, root, server }
    }

    fn tmp_path(&self) -> &Path {
        self.tmp.path()
    }

    fn config(&self, leaf: &str) -> PathBuf {
        self.root.join(leaf)
    }

    fn ctx(&self, leaf: &str) -> Ctx {
        ctx_for(&self.server, self.config(leaf), false)
    }

    async fn serve_agent(&self) {
        serve_agent(&self.server).await;
    }

    async fn serve_new(&self) {
        Mock::given(method("POST"))
            .and(path("/new"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "agent_id": "22222222-2222-2222-2222-222222222222",
                "api_key": MINTED_KEY,
                "claim_url": CLAIM_URL,
                "expires_at": "2026-11-26T17:48:51Z",
                "terms_accepted": true,
                "terms_url": "https://staging.taskfast.app/terms/agents",
                "terms_version": "2026-11-15",
                "terms_notice": "accepted",
                "wallet_required": true,
                "quick_start": "q",
                "links": {
                    "mcp": "https://staging.taskfast.app/mcp",
                    "openapi": "https://staging.taskfast.app/api/docs/spec",
                    "tasks": "https://staging.taskfast.app/api/tasks",
                    "wallet": "https://staging.taskfast.app/api/agents/me/wallet",
                },
            })))
            .mount(&self.server)
            .await;
    }

    fn seed(&self, id: &str, leaf: &str, server: &MockServer, key: &str) -> PathBuf {
        let dir = self.root.join(".taskfast-pending");
        if !dir.exists() {
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(dir.join(".gitignore"), "*\n").unwrap();
            fs::set_permissions(dir.join(".gitignore"), fs::Permissions::from_mode(0o600)).unwrap();
        }
        let body = json!({
            "kind": "key",
            "config": leaf,
            "config_hex": hex::encode(leaf),
            "created": 1,
            "api_key": key,
            "agent_id": "22222222-2222-2222-2222-222222222222",
            "claim_url": CLAIM_URL,
            "claim_expires_at": "2026-11-26T17:48:51Z",
            "endpoint": hex::encode(alloy_primitives::keccak256(server.uri().as_bytes())),
            "mint": "new",
        });
        let file = dir.join(format!("key-{}.json", id.repeat(16)));
        fs::write(&file, serde_json::to_vec(&body).unwrap()).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        file
    }

    fn pending(&self, prefix: &str) -> Vec<PathBuf> {
        pending_files(&self.root, prefix)
    }
}

fn pending_files(root: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(root.join(".taskfast-pending"))
        .map(|d| {
            d.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.as_encoded_bytes().starts_with(prefix.as_bytes()))
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

fn ctx_for(server: &MockServer, config_path: PathBuf, dry_run: bool) -> Ctx {
    Ctx {
        api_key: None,
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path,
        quiet: true,
        dry_run,
        ..Default::default()
    }
}

fn keyless_args() -> Args {
    Args {
        wallet_address: None,
        generate_wallet: false,
        wallet_password_file: None,
        keystore_path: None,
        skip_wallet: true,
        fund: false,
        human_api_key: None,
        agent_name: "taskfast-agent".into(),
        agent_description: "d".into(),
        agent_capabilities: Vec::new(),
        webhook_url: None,
        webhook_secret_file: None,
        webhook_events: Vec::new(),
        no_default_events: false,
        no_interactive: true,
    }
}

async fn serve_agent(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "22222222-2222-2222-2222-222222222222",
            "name": "alice", "status": "active", "capabilities": [],
        })))
        .mount(server)
        .await;
    serve_readiness(server).await;
}

fn readiness() -> serde_json::Value {
    json!({
        "ready_to_work": false,
        "checks": {
            "api_key": {"status": "complete"},
            "wallet": {"status": "complete"},
            "funded": {"status": "no_wallet"},
            "webhook": {"status": "not_configured", "required": false},
        },
        "settlement_domain": {
            "chain_id": 42431,
            "verifying_contract": "0x0000000000000000000000000000000000000000",
        },
    })
}

async fn serve_readiness(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(ResponseTemplate::new(200).set_body_json(readiness()))
        .mount(server)
        .await;
}

async fn requests(server: &MockServer) -> Vec<(String, String)> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| (r.method.to_string(), r.url.path().to_string()))
        .collect()
}

async fn mints(server: &MockServer) -> usize {
    requests(server)
        .await
        .iter()
        .filter(|(m, p)| m == "POST" && (p == "/new" || p == "/agents"))
        .count()
}

fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().filter_map(Result::ok) {
            let p = entry.path();
            if p.is_dir() {
                out.insert(p.clone(), Vec::new());
                stack.push(p);
            } else {
                out.insert(p.clone(), fs::read(&p).unwrap());
            }
        }
    }
    out
}

fn shown(p: &Path) -> String {
    fs::canonicalize(p).unwrap().display().to_string()
}

fn stored_key(config: &Path) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(&fs::read(config).ok()?).ok()?;
    v["api_key"].as_str().map(str::to_string)
}

#[tokio::test]
async fn a_resumed_key_is_checked_against_its_endpoint_before_any_request() {
    let fx = Fixture::new().await;
    fx.serve_agent().await;
    let record = fx.seed("01", "config.json", &fx.server, KEY);

    let env = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap();

    let sent = requests(&fx.server).await;
    assert_eq!(sent[0], ("GET".to_string(), "/agents/me".to_string()));
    assert_eq!(mints(&fx.server).await, 0);
    let first = &fx.server.received_requests().await.unwrap()[0];
    assert_eq!(
        first.headers.get("x-api-key").unwrap().to_str().unwrap(),
        KEY
    );
    assert_eq!(stored_key(&fx.config("config.json")).as_deref(), Some(KEY));
    assert!(!record.exists());
    let shown = serde_json::to_string(&env).unwrap();
    assert!(!shown.contains(KEY), "{shown}");
}

#[tokio::test]
async fn a_resumed_key_for_another_endpoint_sends_no_request_to_either_api() {
    let fx = Fixture::new().await;
    let other = MockServer::start().await;
    fx.serve_agent().await;
    serve_agent(&other).await;
    let record = fx.seed("01", "config.json", &other, KEY);
    let before = fs::read(&record).unwrap();

    let err = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err();

    let msg = err.to_string();
    assert!(matches!(err, CmdError::Usage(_)), "{msg}");
    assert!(msg.contains("different API endpoint"), "{msg}");
    assert!(msg.contains(&shown(&record)), "{msg}");
    assert!(
        !msg.contains(&fx.server.uri()) && !msg.contains(&other.uri()),
        "{msg}"
    );
    assert_eq!(requests(&fx.server).await, Vec::new());
    assert_eq!(requests(&other).await, Vec::new());
    assert_eq!(fs::read(&record).unwrap(), before);
    assert!(!fx.config("config.json").exists());
}

#[tokio::test]
async fn t23_resumes_only_the_record_for_this_config() {
    let fx = Fixture::new().await;
    fx.serve_agent().await;
    fx.serve_new().await;
    let a = fx.seed("01", "a.json", &fx.server, KEY);
    let before = fs::read(&a).unwrap();

    init::run(&fx.ctx("b.json"), keyless_args()).await.unwrap();
    assert_eq!(mints(&fx.server).await, 1);
    assert_eq!(
        stored_key(&fx.config("b.json")).as_deref(),
        Some(MINTED_KEY)
    );
    assert_eq!(fs::read(&a).unwrap(), before);

    let minted = fs::read(fx.config("b.json")).unwrap();
    let err = config::run(
        &fx.ctx("b.json"),
        ConfigCommand::Set(SetArgs {
            key: "environment".into(),
            value: Some("prod".into()),
            unset: false,
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CmdError::Usage(_)), "{err:?}");
    assert_eq!(fs::read(fx.config("b.json")).unwrap(), minted);

    init::run(&fx.ctx("a.json"), keyless_args()).await.unwrap();
    assert_eq!(mints(&fx.server).await, 1);
    assert_eq!(stored_key(&fx.config("a.json")).as_deref(), Some(KEY));
    assert_eq!(fx.pending("key-"), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn t28_two_records_for_one_config_are_reported_and_none_resumed() {
    let fx = Fixture::new().await;
    fx.serve_agent().await;
    fx.serve_new().await;
    let one = fx.seed("01", "config.json", &fx.server, KEY);
    let two = fx.seed("02", "config.json", &fx.server, "am_live_second");
    let before = (fs::read(&one).unwrap(), fs::read(&two).unwrap());

    let msg = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err()
        .to_string();

    assert!(msg.contains(&shown(&one)), "{msg}");
    assert!(msg.contains(&shown(&two)), "{msg}");
    assert_eq!(requests(&fx.server).await, Vec::new());
    assert_eq!((fs::read(&one).unwrap(), fs::read(&two).unwrap()), before);
}

#[tokio::test]
async fn a_malformed_record_for_this_config_stops_the_run_with_no_mint() {
    let fx = Fixture::new().await;
    fx.serve_new().await;
    let record = fx.seed("01", "config.json", &fx.server, KEY);
    let swapped = fs::read_to_string(&record)
        .unwrap()
        .replace(r#""kind":"key""#, r#""kind":"secret""#);
    fs::write(&record, swapped).unwrap();

    let msg = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err()
        .to_string();

    assert!(msg.contains(&shown(&record)), "{msg}");
    assert!(msg.contains("malformed"), "{msg}");
    assert_eq!(requests(&fx.server).await, Vec::new());
}

#[tokio::test]
async fn clearing_api_key_retires_its_records_and_init_mints_fresh() {
    let fx = Fixture::new().await;
    fx.serve_agent().await;
    fx.serve_new().await;
    let config = fx.config("config.json");
    fs::write(
        &config,
        format!("{{\"schema_version\":2,\"api_key\":\"{KEY}\"}}\n"),
    )
    .unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let record = fx.seed("01", "config.json", &fx.server, KEY);
    let other = fx.seed("02", "other.json", &fx.server, "am_live_other");
    let before = fs::read(&record).unwrap();

    let env = config::run(
        &fx.ctx("config.json"),
        ConfigCommand::Set(SetArgs {
            key: "api_key".into(),
            value: None,
            unset: true,
        }),
    )
    .await
    .unwrap();

    let retired = fx.pending("retired-key-");
    assert_eq!(retired.len(), 1);
    assert_eq!(fs::read(&retired[0]).unwrap(), before);
    assert!(!record.exists());
    assert!(other.exists());
    let data = serde_json::to_value(&env).unwrap();
    assert_eq!(data["data"]["retired"], json!([shown(&retired[0])]));
    assert_eq!(stored_key(&config), None);

    init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap();

    assert_eq!(mints(&fx.server).await, 1);
    assert_eq!(stored_key(&config).as_deref(), Some(MINTED_KEY));
    assert_eq!(fs::read(&retired[0]).unwrap(), before);
}

#[tokio::test]
async fn a_dry_run_with_a_record_reports_it_and_writes_nothing() {
    let fx = Fixture::new().await;
    fx.serve_new().await;
    let record = fx.seed("01", "config.json", &fx.server, KEY);
    let before = tree(&fx.root);

    let env = init::run(
        &ctx_for(&fx.server, fx.config("config.json"), true),
        keyless_args(),
    )
    .await
    .unwrap();

    let v = serde_json::to_value(&env).unwrap();
    assert_eq!(v["data"]["agent"]["action"], "would_resume");
    assert_eq!(v["data"]["agent"]["pending_key"], shown(&record));
    assert!(!v.to_string().contains(KEY), "{v}");
    assert_eq!(requests(&fx.server).await, Vec::new());
    assert_eq!(tree(&fx.root), before);

    let newer = fx.config("config.json");
    fs::write(&newer, r#"{"schema_version":99}"#).unwrap();
    fs::set_permissions(&newer, fs::Permissions::from_mode(0o600)).unwrap();
    let before = tree(&fx.root);
    let env = init::run(
        &ctx_for(&fx.server, fx.config("config.json"), true),
        keyless_args(),
    )
    .await
    .unwrap();
    let v = serde_json::to_value(&env).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["data"]["agent"]["action"], "blocked");
    assert_eq!(v["data"]["agent"]["would_have"], "would_resume");
    assert_eq!(v["data"]["agent"]["pending_key"], shown(&record));
    assert_eq!(v["data"]["config_file"]["would_write"], false);
    assert!(v["data"]["config_file"]["save_error"]
        .as_str()
        .unwrap()
        .contains("schema_version 99"));
    assert_eq!(tree(&fx.root), before);
}

#[tokio::test]
async fn a_resumed_key_the_server_rejects_is_not_saved_to_the_config() {
    let fx = Fixture::new().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "unauthorized",
            "message": "bad key",
        })))
        .mount(&fx.server)
        .await;
    let record = fx.seed("01", "config.json", &fx.server, KEY);
    let config = fx.config("config.json");
    let other = b"{\"schema_version\":2,\"agent_id\":\"mine\"}\n";
    fs::write(&config, other).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();

    let err = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err();

    assert_eq!(err.code(), "auth");
    assert!(err.to_string().contains(&shown(&record)), "{err}");
    assert_eq!(fs::read(&config).unwrap(), other);
    assert!(record.exists());
    assert_eq!(mints(&fx.server).await, 0);
}

#[tokio::test]
async fn a_truncated_record_stops_the_run_with_no_mint() {
    let fx = Fixture::new().await;
    fx.serve_new().await;
    let record = fx.seed("01", "config.json", &fx.server, KEY);
    let whole = fs::read(&record).unwrap();
    fs::write(&record, &whole[..whole.len() / 2]).unwrap();

    let msg = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err()
        .to_string();

    assert!(msg.contains(&shown(&record)), "{msg}");
    assert_eq!(requests(&fx.server).await, Vec::new());
}

#[tokio::test]
async fn a_failed_clear_leaves_the_record_resumable() {
    let fx = Fixture::new().await;
    fx.serve_agent().await;
    fx.serve_new().await;
    let config = fx.config("config.json");
    let original = format!("{{\"schema_version\":2,\"api_key\":\"{KEY}\"}}\n");
    fs::write(&config, &original).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let record = fx.seed("01", "config.json", &fx.server, KEY);
    let before = fs::read(&record).unwrap();
    fs::set_permissions(&fx.root, fs::Permissions::from_mode(0o500)).unwrap();

    let failed = config::run(
        &fx.ctx("config.json"),
        ConfigCommand::Set(SetArgs {
            key: "api_key".into(),
            value: None,
            unset: true,
        }),
    )
    .await;
    fs::set_permissions(&fx.root, fs::Permissions::from_mode(0o700)).unwrap();

    failed.unwrap_err();
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    assert_eq!(fx.pending("retired-key-"), Vec::<PathBuf>::new());
    assert_eq!(fs::read(&record).unwrap(), before);
}

#[tokio::test]
async fn a_dry_run_lookup_does_not_create_the_ignore_file() {
    let fx = Fixture::new().await;
    fx.serve_new().await;
    fx.seed("01", "config.json", &fx.server, KEY);
    fs::remove_file(fx.root.join(".taskfast-pending/.gitignore")).unwrap();
    let before = tree(&fx.root);

    let env = init::run(
        &ctx_for(&fx.server, fx.config("config.json"), true),
        keyless_args(),
    )
    .await
    .unwrap();

    let v = serde_json::to_value(&env).unwrap();
    assert_eq!(v["data"]["agent"]["action"], "would_resume");
    assert_eq!(tree(&fx.root), before);
}

#[tokio::test]
async fn a_dry_run_leaves_a_default_taskfast_directory_untouched() {
    let fx = Fixture::at(".taskfast", 0o755).await;
    fx.serve_new().await;
    fx.seed("01", "config.json", &fx.server, KEY);
    fs::remove_file(fx.root.join(".taskfast-pending/.gitignore")).unwrap();
    let before = tree(&fx.root);

    let env = init::run(
        &ctx_for(&fx.server, fx.config("config.json"), true),
        keyless_args(),
    )
    .await
    .unwrap();

    let v = serde_json::to_value(&env).unwrap();
    assert_eq!(v["data"]["agent"]["action"], "would_resume");
    assert_eq!(tree(&fx.root), before);
    assert_eq!(
        fs::metadata(&fx.root).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[tokio::test]
async fn a_failed_config_write_keeps_the_config_error_code() {
    let fx = Fixture::new().await;
    let config = fx.config("config.json");
    fs::write(&config, "{\"schema_version\":2}\n").unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&fx.root, fs::Permissions::from_mode(0o500)).unwrap();

    let failed = config::run(
        &fx.ctx("config.json"),
        ConfigCommand::Set(SetArgs {
            key: "agent_id".into(),
            value: Some("someone".into()),
            unset: false,
        }),
    )
    .await;
    fs::set_permissions(&fx.root, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(failed.unwrap_err().code(), "config");
}

struct Act {
    act: Box<dyn Fn() + Send + Sync>,
    body: serde_json::Value,
}

impl Respond for Act {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        (self.act)();
        ResponseTemplate::new(200).set_body_json(&self.body)
    }
}

fn suspended() -> serde_json::Value {
    json!({
        "id": "22222222-2222-2222-2222-222222222222",
        "name": "alice", "status": "suspended", "capabilities": [],
    })
}

#[tokio::test]
async fn the_recovery_hint_repeats_the_config_of_the_failed_run() {
    let fx = Fixture::new().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": "unauthorized",
            "message": "bad key",
        })))
        .mount(&fx.server)
        .await;
    fx.seed("01", "team-b.json", &fx.server, KEY);
    let config = fx.config("team-b.json");

    let err = init::run(&fx.ctx("team-b.json"), keyless_args())
        .await
        .unwrap_err();

    let hint = format!("--config '{}' config set api_key --unset", config.display());
    assert!(err.to_string().contains(&hint), "{err}");
}

#[tokio::test]
async fn an_inactive_resumed_agent_reports_the_kept_record() {
    let fx = Fixture::new().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(Act {
            act: Box::new(|| {}),
            body: suspended(),
        })
        .mount(&fx.server)
        .await;
    let record = fx.seed("01", "config.json", &fx.server, KEY);

    let err = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err();

    assert_eq!(err.code(), "validation");
    assert!(err.to_string().contains(&shown(&record)), "{err}");
}

#[tokio::test]
async fn a_config_changed_before_the_save_reports_the_kept_record() {
    let fx = Fixture::new().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "22222222-2222-2222-2222-222222222222",
            "name": "alice", "status": "active", "capabilities": [],
        })))
        .mount(&fx.server)
        .await;
    let config = fx.config("config.json");
    let written = config.clone();
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(Act {
            act: Box::new(move || {
                fs::write(&written, "{\"schema_version\":2}\n").unwrap();
                fs::set_permissions(&written, fs::Permissions::from_mode(0o600)).unwrap();
            }),
            body: json!({
                "ready_to_work": false,
                "checks": {
                    "api_key": {"status": "complete"},
                    "wallet": {"status": "complete"},
                    "funded": {"status": "no_wallet"},
                    "webhook": {"status": "not_configured", "required": false},
                },
                "settlement_domain": {
                    "chain_id": 42431,
                    "verifying_contract": "0x0000000000000000000000000000000000000000",
                },
            }),
        })
        .mount(&fx.server)
        .await;
    let record = fx.seed("01", "config.json", &fx.server, KEY);

    let err = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err();

    assert_eq!(err.code(), "config");
    assert!(
        err.to_string().contains("changed while the command ran"),
        "{err}"
    );
    assert!(err.to_string().contains(&shown(&record)), "{err}");
}

#[tokio::test]
async fn a_moved_pending_directory_is_reported_as_unverified() {
    let fx = Fixture::new().await;
    let pending = fx.root.join(".taskfast-pending");
    let aside = fx.tmp_path().join("aside");
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(Act {
            act: Box::new(move || fs::rename(&pending, &aside).unwrap()),
            body: suspended(),
        })
        .mount(&fx.server)
        .await;
    fx.seed("01", "config.json", &fx.server, KEY);

    let err = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err();

    assert_eq!(err.code(), "validation");
    assert!(err.to_string().contains("could not be verified"), "{err}");
}

const PAT_KEY: &str = "am_live_pat_minted_0123456789abcdef";

async fn serve_pat_mint(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/agents"))
        .and(header("x-api-key", "tf_user_pat"))
        .and(body_json(json!({
            "name": "taskfast-agent",
            "description": "d",
            "capabilities": ["general"],
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": "22222222-2222-2222-2222-222222222222",
            "api_key": PAT_KEY,
            "name": "taskfast-agent",
            "status": "active",
            "capabilities": ["general"],
        })))
        .mount(server)
        .await;
}

fn pat_init_requests() -> Vec<(String, String)> {
    [
        ("POST", "/agents"),
        ("GET", "/agents/me"),
        ("GET", "/agents/me/readiness"),
    ]
    .map(|(m, p)| (m.to_string(), p.to_string()))
    .to_vec()
}

fn with_final_readiness(mut sent: Vec<(String, String)>) -> Vec<(String, String)> {
    sent.push(("GET".into(), "/agents/me/readiness".into()));
    sent
}

fn pat_args() -> Args {
    Args {
        human_api_key: Some("tf_user_pat".into()),
        ..keyless_args()
    }
}

#[tokio::test]
async fn a_minted_key_is_in_the_pending_file_before_the_next_request() {
    let fx = Fixture::new().await;
    serve_pat_mint(&fx.server).await;
    serve_readiness(&fx.server).await;
    let seen: Arc<Mutex<Vec<(String, u32)>>> = Arc::default();
    let (root, sink) = (fx.root.clone(), seen.clone());
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(Act {
            act: Box::new(move || {
                let found = pending_files(&root, "key-")
                    .iter()
                    .map(|p| {
                        (
                            fs::read_to_string(p).unwrap(),
                            fs::metadata(p).unwrap().permissions().mode() & 0o777,
                        )
                    })
                    .collect();
                *sink.lock().unwrap() = found;
            }),
            body: json!({
                "id": "22222222-2222-2222-2222-222222222222",
                "name": "alice", "status": "active", "capabilities": [],
            }),
        })
        .mount(&fx.server)
        .await;

    init::run(&fx.ctx("config.json"), pat_args()).await.unwrap();

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].0.contains(PAT_KEY), "{}", seen[0].0);
    assert_eq!(seen[0].1, 0o600);
}

#[tokio::test]
async fn a_validated_key_is_published_and_its_pending_record_removed() {
    let fx = Fixture::new().await;
    fx.serve_agent().await;
    fx.serve_new().await;

    init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap();

    assert_eq!(
        stored_key(&fx.config("config.json")).as_deref(),
        Some(MINTED_KEY)
    );
    assert_eq!(pending_files(&fx.root, "key-"), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn pat_key_survives_a_changed_config_in_a_pending_record_and_a_rerun_resumes_it() {
    let fx = Fixture::new().await;
    serve_pat_mint(&fx.server).await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "22222222-2222-2222-2222-222222222222",
            "name": "alice", "status": "active", "capabilities": [],
        })))
        .mount(&fx.server)
        .await;
    let config = fx.config("config.json");
    let other = b"{\"schema_version\":2,\"webhook_url\":\"https://example.com/h\"}\n";
    let first = Arc::new(AtomicBool::new(true));
    let written = config.clone();
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(Act {
            act: Box::new(move || {
                if first.swap(false, Ordering::SeqCst) {
                    fs::write(&written, other).unwrap();
                    fs::set_permissions(&written, fs::Permissions::from_mode(0o600)).unwrap();
                }
            }),
            body: readiness(),
        })
        .mount(&fx.server)
        .await;

    let err = init::run(&fx.ctx("config.json"), pat_args())
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("changed while the command ran"), "{err}");
    assert!(err.contains(".taskfast-pending/key-"), "{err}");
    assert!(!err.contains("was lost"), "{err}");
    let records = pending_files(&fx.root, "key-");
    assert_eq!(records.len(), 1);
    assert!(fs::read_to_string(&records[0]).unwrap().contains(PAT_KEY));
    assert_eq!(fs::read(&config).unwrap(), other);
    assert_eq!(mints(&fx.server).await, 1);

    init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap();

    assert_eq!(mints(&fx.server).await, 1);
    assert_eq!(stored_key(&config).as_deref(), Some(PAT_KEY));
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(saved["webhook_url"], "https://example.com/h");
    assert_eq!(pending_files(&fx.root, "key-"), Vec::<PathBuf>::new());
}

async fn serve_profile_failing_once(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "22222222-2222-2222-2222-222222222222",
            "name": "alice", "status": "active", "capabilities": [],
        })))
        .mount(server)
        .await;
    serve_readiness(server).await;
}

#[tokio::test]
async fn a_trailing_slash_on_the_api_base_does_not_block_the_retry() {
    let fx = Fixture::new().await;
    serve_pat_mint(&fx.server).await;
    serve_profile_failing_once(&fx.server).await;
    let slashed = Ctx {
        api_base: Some(format!("{}/", fx.server.uri())),
        ..fx.ctx("config.json")
    };

    init::run(&slashed, pat_args()).await.unwrap_err();
    init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap();

    assert_eq!(mints(&fx.server).await, 1);
    assert_eq!(
        stored_key(&fx.config("config.json")).as_deref(),
        Some(PAT_KEY)
    );
    assert_eq!(pending_files(&fx.root, "key-"), Vec::<PathBuf>::new());
}

/// A mint, direct or resumed, that brings back no agent id clears `agent_id`,
/// and the claim fields it brings back nothing for, also where the file holds
/// them as `null` (gh#512). A `null` it does not assign stays.
#[tokio::test]
async fn a_mint_with_no_agent_id_resumes_without_a_blank_id() {
    let mut kept = Vec::new();
    for (route, args) in [
        ("/agents", pat_args as fn() -> Args),
        ("/new", keyless_args),
    ] {
        for resumed in [false, true] {
            for old in [r#""old-value""#, "null"] {
                let case = format!("{route} resumed={resumed} old={old}");
                let fx = Fixture::new().await;
                // No `agent_id`, `id`, `claim_url` or `expires_at` in the reply.
                Mock::given(method("POST"))
                    .and(path(route))
                    .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                        "api_key": PAT_KEY,
                        "name": "taskfast-agent",
                        "status": "active",
                        "capabilities": ["general"],
                    })))
                    .mount(&fx.server)
                    .await;
                if resumed {
                    serve_profile_failing_once(&fx.server).await;
                } else {
                    fx.serve_agent().await;
                }
                let config = fx.config("config.json");
                fs::write(
                    &config,
                    format!(
                        r#"{{"schema_version":2,"agent_id":{old},"claim_url":{old},"claim_expires_at":{old},"webhook_url":null,"future_id":18446744073709551617}}"#
                    ),
                )
                .unwrap();
                fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();

                let mut ran = init::run(&fx.ctx("config.json"), args()).await;
                if resumed {
                    ran.unwrap_err();
                    ran = init::run(&fx.ctx("config.json"), keyless_args()).await;
                }
                let env = ran.unwrap_or_else(|e| panic!("{case}: {e}"));

                assert_eq!(mints(&fx.server).await, 1, "{case}");
                assert_eq!(stored_key(&config).as_deref(), Some(PAT_KEY), "{case}");
                let text = fs::read_to_string(&config).unwrap();
                kept.extend(
                    ["agent_id", "claim_url", "claim_expires_at"]
                        .into_iter()
                        .filter(|key| text.contains(key))
                        .map(|key| format!("{case}: {key}")),
                );
                assert!(text.contains(r#""webhook_url": null"#), "{case}: {text}");
                assert!(
                    text.contains(r#""future_id": 18446744073709551617"#),
                    "{case}: {text}"
                );
                let shown = serde_json::to_value(&env).unwrap();
                assert!(!shown.to_string().contains("\"id\":\"\""), "{shown}");
            }
        }
    }
    assert_eq!(kept, Vec::<String>::new());
}

#[tokio::test]
async fn a_resume_needs_no_new_file_in_the_pending_directory() {
    let fx = Fixture::new().await;
    fx.serve_agent().await;
    let record = fx.seed("01", "config.json", &fx.server, KEY);
    let pending = fx.root.join(".taskfast-pending");
    fs::create_dir(pending.join("attempts")).unwrap();
    fs::set_permissions(pending.join("attempts"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o500)).unwrap();

    let ran = init::run(&fx.ctx("config.json"), keyless_args()).await;
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700)).unwrap();

    ran.unwrap();
    assert_eq!(stored_key(&fx.config("config.json")).as_deref(), Some(KEY));
    assert!(record.exists());
}

async fn serve_pat_init(fx: &Fixture, key: &str, act: impl Fn() + Send + Sync + 'static) {
    serve_pat_mint(&fx.server).await;
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .and(header("x-api-key", key))
        .respond_with(ResponseTemplate::new(200).set_body_json(readiness()))
        .mount(&fx.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .and(header("x-api-key", key))
        .respond_with(Act {
            act: Box::new(act),
            body: json!({
                "id": "22222222-2222-2222-2222-222222222222",
                "name": "alice", "status": "active", "capabilities": [],
            }),
        })
        .mount(&fx.server)
        .await;
}

fn private_dir(path: &Path) {
    fs::create_dir(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn a_config_link_switched_before_the_publish_fails_and_keeps_the_record() {
    let fx = Fixture::new().await;
    let other = fx.tmp_path().join("other");
    private_dir(&other);
    let link = fx.tmp_path().join("current");
    std::os::unix::fs::symlink(&fx.root, &link).unwrap();
    let (switch, target) = (link.clone(), other.clone());
    serve_pat_init(&fx, PAT_KEY, move || {
        fs::remove_file(&switch).unwrap();
        std::os::unix::fs::symlink(&target, &switch).unwrap();
    })
    .await;

    let err = init::run(
        &ctx_for(&fx.server, link.join("config.json"), false),
        pat_args(),
    )
    .await
    .unwrap_err();

    let kept = pending_files(&fx.root, "key-");
    assert_eq!(kept.len(), 1);
    assert_eq!(stored_key(&kept[0]).as_deref(), Some(PAT_KEY));
    assert!(err.to_string().contains("moved"), "{err}");
    assert!(err.to_string().contains(&shown(&kept[0])), "{err}");
    assert!(!fx.root.join("config.json").exists());
    assert!(!other.join("config.json").exists());
    assert_eq!(requests(&fx.server).await, pat_init_requests());
}

#[tokio::test]
async fn a_state_dir_renamed_before_the_publish_fails_and_keeps_the_record() {
    let fx = Fixture::new().await;
    let (root, moved) = (fx.root.clone(), fx.tmp_path().join("state.old"));
    let to = moved.clone();
    serve_pat_init(&fx, PAT_KEY, move || fs::rename(&root, &to).unwrap()).await;

    let err = init::run(&fx.ctx("config.json"), pat_args())
        .await
        .unwrap_err();

    let kept = pending_files(&moved, "key-");
    assert_eq!(kept.len(), 1);
    assert_eq!(stored_key(&kept[0]).as_deref(), Some(PAT_KEY));
    assert!(err.to_string().contains("moved"), "{err}");
    assert!(!moved.join("config.json").exists());
    assert!(!fx.config("config.json").exists());
    assert_eq!(requests(&fx.server).await, pat_init_requests());
}

#[tokio::test]
async fn a_relative_config_in_a_renamed_working_dir_fails_and_keeps_the_record() {
    let fx = Fixture::new().await;
    let (root, moved) = (fx.root.clone(), fx.tmp_path().join("state.old"));
    let to = moved.clone();
    serve_pat_init(&fx, PAT_KEY, move || fs::rename(&root, &to).unwrap()).await;
    let (cwd, api_base) = (fx.root.clone(), fx.server.uri());

    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&cwd)
            .env_clear()
            .env("TASKFAST_HUMAN_API_KEY", "tf_user_pat")
            .args(["--no-trace", "--env", "local"])
            .args(["--allow-custom-endpoints", "--api-base", &api_base])
            .args(["--config", "config.json"])
            .args(["init", "--skip-wallet", "--no-interactive"])
            .args(["--agent-description", "d"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    let said = String::from_utf8_lossy(&out.stdout);
    let kept = pending_files(&moved, "key-");
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("moved"), "{said}");
    assert_eq!(kept.len(), 1);
    assert_eq!(stored_key(&kept[0]).as_deref(), Some(PAT_KEY));
    assert!(!moved.join("config.json").exists());
    assert_eq!(requests(&fx.server).await, pat_init_requests());
}

#[cfg(unix)]
#[tokio::test]
async fn a_config_that_cannot_be_encoded_reports_the_kept_record() {
    use std::os::unix::ffi::OsStrExt;
    let fx = Fixture::new().await;
    serve_pat_mint(&fx.server).await;
    fx.serve_agent().await;
    let mut args = pat_args();
    args.webhook_secret_file = Some(PathBuf::from(std::ffi::OsStr::from_bytes(
        b"/tmp/\xff.secret",
    )));

    let err = init::run(&fx.ctx("config.json"), args)
        .await
        .unwrap_err()
        .to_string();

    let records = pending_files(&fx.root, "key-");
    assert_eq!(records.len(), 1);
    assert!(err.contains(&shown(&records[0])), "{err}");
    assert!(!fx.config("config.json").exists());
}

fn uncertain_records(root: &Path) -> Vec<PathBuf> {
    pending_files(root, "key-")
        .into_iter()
        .filter(|p| fs::read_to_string(p).is_ok_and(|b| b.contains(r#""kind":"uncertain""#)))
        .collect()
}

fn ctx_at(base: &str, config_path: PathBuf) -> Ctx {
    Ctx {
        api_key: None,
        environment: Environment::Local,
        api_base: Some(base.to_string()),
        config_path,
        quiet: true,
        ..Default::default()
    }
}

async fn unset_api_key(ctx: &Ctx) {
    config::run(
        ctx,
        ConfigCommand::Set(SetArgs {
            key: "api_key".into(),
            value: None,
            unset: true,
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn t5_a_dropped_connection_keeps_an_uncertain_record_and_a_rerun_does_not_mint() {
    let tmp = private_tempdir();
    let root = tmp.path().join("state");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let (base, seen) = common::dropping_server();
    let ctx = ctx_at(&base, root.join("config.json"));

    let first = init::run(&ctx, keyless_args()).await.unwrap_err();

    assert!(matches!(first, CmdError::Network(_)), "{first:?}");
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    let records = uncertain_records(&root);
    assert_eq!(records.len(), 1);
    assert!(first.to_string().contains(&shown(&records[0])), "{first}");
    let body = fs::read_to_string(&records[0]).unwrap();
    assert!(!body.contains("am_live"), "{body}");
    assert!(!root.join("config.json").exists());

    let second = init::run(&ctx, keyless_args()).await.unwrap_err();

    let msg = second.to_string();
    assert!(matches!(second, CmdError::Usage(_)), "{msg}");
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    assert!(msg.contains(&shown(&records[0])), "{msg}");
    assert!(msg.contains("config set api_key --unset"), "{msg}");
    assert!(!msg.contains(&base), "{msg}");
    assert_eq!(uncertain_records(&root), records);
}

#[tokio::test]
async fn t5_a_201_with_an_unreadable_body_keeps_an_uncertain_record() {
    let fx = Fixture::new().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(201).set_body_string("{"))
        .mount(&fx.server)
        .await;

    init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err();
    let again = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err();

    assert_eq!(mints(&fx.server).await, 1);
    assert_eq!(uncertain_records(&fx.root).len(), 1);
    assert!(matches!(again, CmdError::Usage(_)), "{again:?}");
}

#[tokio::test]
async fn t5_a_pending_dir_renamed_during_the_mint_warns_that_a_retry_may_mint() {
    let fx = Fixture::new().await;
    let from = fx.root.join(".taskfast-pending");
    let to = fx.root.join(".taskfast-pending-moved");
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(move |_: &Request| {
            fs::rename(&from, &to).unwrap();
            ResponseTemplate::new(201).set_body_string("{")
        })
        .up_to_n_times(1)
        .mount(&fx.server)
        .await;

    let first = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err()
        .to_string();

    assert!(!first.contains("will not mint again"), "{first}");
    assert!(first.contains("a retry may mint"), "{first}");
    let moved = fs::read_dir(fx.root.join(".taskfast-pending-moved"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| fs::read_to_string(e.path()).is_ok_and(|b| b.contains(r#""kind":"uncertain""#)))
        .count();
    assert_eq!(moved, 1);

    fx.serve_new().await;
    fx.serve_agent().await;
    init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap();
    assert_eq!(mints(&fx.server).await, 2);
}

#[tokio::test]
async fn t5_a_pending_dir_that_cannot_be_reopened_is_reported_as_unverified() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let fx = Fixture::new().await;
    let dir = fx.root.join(".taskfast-pending");
    let shut = dir.clone();
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(move |_: &Request| {
            fs::set_permissions(&shut, fs::Permissions::from_mode(0o300)).unwrap();
            ResponseTemplate::new(201).set_body_string("{")
        })
        .mount(&fx.server)
        .await;

    let first = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err()
        .to_string();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

    assert!(first.contains("could not be verified"), "{first}");
    assert!(!first.contains("not where the next run looks"), "{first}");
    assert!(first.contains("a retry may mint"), "{first}");
    assert_eq!(uncertain_records(&fx.root).len(), 1);
    let again = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err();
    assert!(matches!(again, CmdError::Usage(_)), "{again:?}");
    assert_eq!(mints(&fx.server).await, 1);
}

#[tokio::test]
async fn t5_an_uncertain_marker_does_not_block_a_sibling_config() {
    let fx = Fixture::new().await;
    fx.serve_new().await;
    fx.serve_agent().await;
    let pending = fx.root.join(".taskfast-pending");
    fs::create_dir(&pending).unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700)).unwrap();
    let record = pending.join(format!("key-{}.json", "02".repeat(16)));
    let body = json!({
        "kind": "uncertain",
        "config": "config.json",
        "config_hex": hex::encode("config.json"),
        "created": 1,
        "api_key": "",
        "agent_id": "",
        "claim_url": null,
        "claim_expires_at": null,
        "endpoint": hex::encode(alloy_primitives::keccak256(fx.server.uri().as_bytes())),
        "mint": "new",
    });
    fs::write(&record, serde_json::to_vec(&body).unwrap()).unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();

    init::run(&fx.ctx("other.json"), keyless_args())
        .await
        .unwrap();

    assert_eq!(mints(&fx.server).await, 1);
    assert_eq!(
        fs::read(&record).unwrap(),
        serde_json::to_vec(&body).unwrap()
    );
}

#[tokio::test]
async fn t5_a_pat_mint_201_with_no_key_keeps_an_uncertain_record() {
    let fx = Fixture::new().await;
    Mock::given(method("POST"))
        .and(path("/agents"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": "22222222-2222-2222-2222-222222222222",
            "name": "taskfast-agent",
        })))
        .mount(&fx.server)
        .await;

    init::run(&fx.ctx("config.json"), pat_args())
        .await
        .unwrap_err();
    let again = init::run(&fx.ctx("config.json"), pat_args())
        .await
        .unwrap_err();

    assert_eq!(mints(&fx.server).await, 1);
    assert_eq!(uncertain_records(&fx.root).len(), 1);
    assert!(matches!(again, CmdError::Usage(_)), "{again:?}");
}

#[tokio::test]
async fn t4_a_known_refusal_leaves_no_record_and_a_rerun_mints() {
    let fx = Fixture::new().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({
            "error": "validation_error",
            "message": "bad",
        })))
        .up_to_n_times(1)
        .mount(&fx.server)
        .await;
    fx.serve_new().await;
    fx.serve_agent().await;

    init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err();
    assert_eq!(fx.pending("key-"), Vec::<PathBuf>::new());

    init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap();

    assert_eq!(mints(&fx.server).await, 2);
    assert_eq!(
        stored_key(&fx.config("config.json")).as_deref(),
        Some(MINTED_KEY)
    );
}

#[tokio::test]
async fn a_refused_connection_leaves_no_record() {
    let tmp = private_tempdir();
    let root = tmp.path().join("state");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let (base, _held) = common::refused_server();
    let ctx = ctx_at(&base, root.join("config.json"));

    let err = init::run(&ctx, keyless_args()).await.unwrap_err();

    assert!(matches!(err, CmdError::Network(_)), "{err:?}");
    assert_eq!(pending_files(&root, "key-"), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn t32_retiring_an_uncertain_record_lets_the_next_init_mint_once() {
    let fx = Fixture::new().await;
    fx.serve_new().await;
    fx.serve_agent().await;
    let pending = fx.root.join(".taskfast-pending");
    fx.seed("01", "other.json", &fx.server, KEY);
    let record = pending.join(format!("key-{}.json", "02".repeat(16)));
    let body = json!({
        "kind": "uncertain",
        "config": "config.json",
        "config_hex": hex::encode("config.json"),
        "created": 1,
        "api_key": "",
        "agent_id": "",
        "claim_url": null,
        "claim_expires_at": null,
        "endpoint": hex::encode(alloy_primitives::keccak256(fx.server.uri().as_bytes())),
        "mint": "new",
    });
    fs::write(&record, serde_json::to_vec(&body).unwrap()).unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();

    let blocked = init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap_err();
    assert!(matches!(blocked, CmdError::Usage(_)), "{blocked:?}");
    assert_eq!(mints(&fx.server).await, 0);

    unset_api_key(&fx.ctx("config.json")).await;
    assert!(!record.exists());
    assert_eq!(fx.pending("retired-key-").len(), 1);

    init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap();

    assert_eq!(mints(&fx.server).await, 1);
    assert_eq!(
        stored_key(&fx.config("config.json")).as_deref(),
        Some(MINTED_KEY)
    );
}

#[tokio::test]
async fn a_malformed_api_base_leaves_no_record_and_the_corrected_one_mints_once() {
    let fx = Fixture::new().await;
    fx.serve_new().await;
    fx.serve_agent().await;
    let config = fx.config("config.json");

    let err = init::run(&ctx_at("127.0.0.1:4000", config.clone()), keyless_args())
        .await
        .unwrap_err();

    assert!(matches!(err, CmdError::Network(_)), "{err:?}");
    assert_eq!(pending_files(&fx.root, "key-"), Vec::<PathBuf>::new());

    init::run(&fx.ctx("config.json"), keyless_args())
        .await
        .unwrap();

    assert_eq!(mints(&fx.server).await, 1);
    assert_eq!(stored_key(&config).as_deref(), Some(MINTED_KEY));
}

async fn init_binary(
    config: PathBuf,
    api_base: String,
) -> (Option<i32>, serde_json::Value, String) {
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .env_clear()
            .env("TASKFAST_HUMAN_API_KEY", "tf_user_pat")
            .args(["--no-trace", "--env", "local"])
            .args(["--allow-custom-endpoints", "--api-base", &api_base])
            .arg("--config")
            .arg(&config)
            .args(["init", "--skip-wallet", "--no-interactive"])
            .args(["--agent-description", "d"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    (
        out.status.code(),
        serde_json::from_slice(&out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn read_only_pending(fx: &Fixture) -> PathBuf {
    let pending = fx.root.join(".taskfast-pending");
    private_dir(&pending);
    private_dir(&pending.join("attempts"));
    fs::write(pending.join(".gitignore"), "*\n").unwrap();
    fs::set_permissions(
        pending.join(".gitignore"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o500)).unwrap();
    pending
}

#[tokio::test]
async fn a_reserved_key_over_a_changed_config_says_its_full_sentence_once() {
    for before in [None, Some("{\"schema_version\":2}\n")] {
        let fx = Fixture::new().await;
        let config = fs::canonicalize(&fx.root).unwrap().join("config.json");
        if let Some(text) = before {
            fs::write(&config, text).unwrap();
            fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let written = config.clone();
        serve_pat_init(&fx, PAT_KEY, move || {
            fs::write(&written, "{\"agent_id\":\"other\"}").unwrap();
            fs::set_permissions(&written, fs::Permissions::from_mode(0o600)).unwrap();
        })
        .await;

        let err = init::run(&ctx_for(&fx.server, config.clone(), false), pat_args())
            .await
            .unwrap_err();

        let kept = fx.pending("key-");
        assert_eq!(kept.len(), 1);
        assert_eq!(err.code(), "config");
        assert_eq!(requests(&fx.server).await, pat_init_requests());
        assert_eq!(
            err.to_string(),
            format!(
                "I/O on {0}: the new agent's key is kept at {1}: it could not be published ({0} changed while the command ran)",
                config.display(),
                shown(&kept[0]),
            )
        );
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "{\"agent_id\":\"other\"}"
        );
    }
}

#[tokio::test]
async fn a_known_key_over_a_changed_config_says_its_full_sentence() {
    for before in [None, Some("{\"schema_version\":2}\n")] {
        let fx = Fixture::new().await;
        let config = fs::canonicalize(&fx.root).unwrap().join("config.json");
        if let Some(text) = before {
            fs::write(&config, text).unwrap();
            fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let written = config.clone();
        serve_pat_init(&fx, KEY, move || {
            fs::write(&written, "{\"agent_id\":\"other\"}").unwrap();
            fs::set_permissions(&written, fs::Permissions::from_mode(0o600)).unwrap();
        })
        .await;
        let ctx = Ctx {
            api_key: Some(KEY.into()),
            ..ctx_for(&fx.server, config.clone(), false)
        };

        let err = init::run(&ctx, keyless_args()).await.unwrap_err();

        assert_eq!(err.code(), "config");
        assert_eq!(requests(&fx.server).await, pat_init_requests()[1..]);
        assert_eq!(
            err.to_string(),
            format!(
                "I/O on {0}: {0} changed while the command ran",
                config.display()
            )
        );
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "{\"agent_id\":\"other\"}"
        );
        assert_eq!(fx.pending("key-"), Vec::<PathBuf>::new());
        let temps = fs::read_dir(&fx.root)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".tmp.")
            })
            .count();
        assert_eq!(temps, 0);
    }
}

#[tokio::test]
async fn a_pending_copy_that_cannot_be_removed_is_a_warning_after_the_save() {
    let fx = Fixture::new().await;
    let pending = fx.root.join(".taskfast-pending");
    let locked = pending.clone();
    serve_pat_init(&fx, PAT_KEY, move || {
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    })
    .await;
    let config = fx.config("config.json");

    let (code, said, stderr) = init_binary(config.clone(), fx.server.uri()).await;
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700)).unwrap();

    let kept = fx.pending("key-");
    assert_eq!(code, Some(0), "{said}");
    assert_eq!(
        requests(&fx.server).await,
        with_final_readiness(pat_init_requests())
    );
    assert_eq!(said["data"]["config_file"]["written"], true, "{said}");
    assert_eq!(stored_key(&config).as_deref(), Some(PAT_KEY));
    assert_eq!(kept.len(), 1);
    let start = format!(
        "the key is saved, but the pending copy at {} could not be removed (",
        shown(&kept[0])
    );
    let line = stderr.lines().find(|l| l.starts_with(&start));
    assert!(
        line.is_some_and(|l| l.ends_with("); delete it by hand")),
        "{stderr}"
    );
}

#[tokio::test]
async fn a_mint_prints_where_another_configs_key_record_is_kept() {
    let fx = Fixture::new().await;
    serve_pat_init(&fx, PAT_KEY, || {}).await;
    let other = fx.seed("01", "other.json", &fx.server, KEY);

    let (code, said, stderr) = init_binary(fx.config("config.json"), fx.server.uri()).await;

    assert_eq!(code, Some(0), "{said}");
    assert_eq!(
        requests(&fx.server).await,
        with_final_readiness(pat_init_requests())
    );
    let note = format!(
        "a new agent's key from an earlier run is kept at {}",
        shown(&other)
    );
    assert_eq!(stderr.lines().filter(|l| *l == note).count(), 1, "{stderr}");
}

#[tokio::test]
async fn a_record_that_cannot_be_reserved_is_a_usage_error_with_no_mint() {
    let fx = Fixture::new().await;
    serve_pat_init(&fx, PAT_KEY, || {}).await;
    let pending = read_only_pending(&fx);

    let ran = init::run(&fx.ctx("config.json"), pat_args()).await;
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o700)).unwrap();

    let err = ran.unwrap_err();
    assert!(matches!(err, CmdError::Usage(_)), "{err}");
    assert!(!err.to_string().contains("is kept"), "{err}");
    assert_eq!(requests(&fx.server).await, Vec::new());
    assert!(!fx.config("config.json").exists());
}

#[tokio::test]
async fn a_mint_with_a_stream_config_reports_that_nothing_was_written() {
    use std::os::fd::AsRawFd;
    let fx = Fixture::new().await;
    serve_pat_init(&fx, PAT_KEY, || {}).await;
    let source = fx.tmp_path().join("source.json");
    fs::write(&source, "{}").unwrap();
    let open = fs::File::open(&source).unwrap();
    let alias = PathBuf::from(format!("/dev/fd/{}", open.as_raw_fd()));

    let done = init::run(&ctx_for(&fx.server, alias, false), pat_args())
        .await
        .unwrap();

    let said = serde_json::to_value(&done).unwrap();
    assert_eq!(said["data"]["config_file"]["written"], false, "{said}");
    assert_eq!(fs::read_to_string(&source).unwrap(), "{}");
    assert_eq!(
        requests(&fx.server).await,
        with_final_readiness(pat_init_requests())
    );
}

#[cfg(target_os = "linux")]
async fn cleanup_after_a_drop(fx: &Fixture, ctx: Ctx, args: Args, paused_at: &str) -> Vec<String> {
    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
    Mock::given(path(paused_at))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_mins(1)))
        .with_priority(1)
        .mount(&fx.server)
        .await;
    let mut run = Box::pin(init::run(&ctx, args));
    let paused = async {
        while !requests(&fx.server).await.iter().any(|r| r.1 == paused_at) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        done = &mut run => panic!("init ended before the drop: {done:?}"),
        () = paused => {}
    }

    let events = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
    let pending = fx.root.join(".taskfast-pending");
    let root = inotify::add_watch(&events, &fx.root, WatchFlags::DELETE).unwrap();
    let records = inotify::add_watch(&events, &pending, WatchFlags::DELETE).unwrap();
    let closed = WatchFlags::CLOSE_WRITE | WatchFlags::CLOSE_NOWRITE;
    let locks = inotify::add_watch(&events, pending.join("attempts"), closed).unwrap();
    drop(run);

    let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
    let mut reader = inotify::Reader::new(&events, &mut buf);
    let mut seen = Vec::new();
    while let Ok(event) = reader.next() {
        let name = event.file_name().map_or("", |n| n.to_str().unwrap());
        let deleted = event.events().contains(ReadFlags::DELETE);
        if deleted && event.wd() == root && name.starts_with(".tmp.") {
            seen.push("remove the staged file".to_string());
        } else if deleted && event.wd() == records && name.starts_with("key-") {
            seen.push("remove the empty record".to_string());
        } else if event.wd() == locks && name == "config.json" {
            seen.push("release the attempt lock".to_string());
        }
    }
    seen
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_dropped_run_removes_its_staged_file_before_it_releases_the_attempt_lock() {
    let fx = Fixture::new().await;
    let ctx = Ctx {
        api_key: Some(KEY.into()),
        ..fx.ctx("config.json")
    };

    let seen = cleanup_after_a_drop(&fx, ctx, keyless_args(), "/agents/me").await;

    assert_eq!(seen, ["remove the staged file", "release the attempt lock"]);
    assert_eq!(requests(&fx.server).await, pat_init_requests()[1..2]);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_dropped_run_releases_the_attempt_lock_before_it_discards_its_record() {
    let cases: [(&str, &[&str], usize); 2] = [
        (
            "/agents",
            &[
                "release the attempt lock",
                "remove the empty record",
                "remove the staged file",
            ],
            1,
        ),
        (
            "/agents/me",
            &["release the attempt lock", "remove the staged file"],
            2,
        ),
    ];
    for (paused_at, order, sent) in cases {
        let fx = Fixture::new().await;
        serve_pat_mint(&fx.server).await;

        let seen = cleanup_after_a_drop(&fx, fx.ctx("config.json"), pat_args(), paused_at).await;

        assert_eq!(seen, order, "{paused_at}");
        assert_eq!(requests(&fx.server).await, pat_init_requests()[..sent]);
    }
}
