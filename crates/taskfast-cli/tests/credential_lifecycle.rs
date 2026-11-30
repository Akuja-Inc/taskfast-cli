// SPDX-License-Identifier: MIT
//! Webhook secret lifecycle against the real filesystem and a mock server.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use taskfast_cli::cmd::webhook::{self, Command, RegisterArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::Environment;

mod common;
use common::private_tempdir;

struct Fixture {
    tmp: tempfile::TempDir,
    root: PathBuf,
    server: MockServer,
}

impl Fixture {
    async fn new() -> Self {
        let tmp = private_tempdir();
        let root = tmp.path().join("state");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            tmp,
            root,
            server: MockServer::start().await,
        }
    }

    fn ctx(&self) -> Ctx {
        Ctx {
            api_key: Some("test-key".into()),
            environment: Environment::Local,
            api_base: Some(self.server.uri()),
            config_path: self.root.join("config.json"),
            quiet: true,
            ..Default::default()
        }
    }

    async fn serve(&self, secret: serde_json::Value) {
        Mock::given(method("PUT"))
            .and(path("/agents/me/webhooks"))
            .respond_with(put_response(secret))
            .mount(&self.server)
            .await;
    }

    async fn serve_with(&self, responder: impl Respond + 'static) {
        Mock::given(method("PUT"))
            .and(path("/agents/me/webhooks"))
            .respond_with(responder)
            .mount(&self.server)
            .await;
    }

    async fn puts(&self) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .len()
    }

    fn pending(&self) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(self.root.join(".taskfast-pending"))
            .map(|d| {
                d.filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .is_some_and(|n| n.as_encoded_bytes().starts_with(b"secret-"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        found.sort();
        found
    }

    async fn register(&self, secret_file: Option<&Path>) -> Result<serde_json::Value, CmdError> {
        webhook::run(
            &self.ctx(),
            Command::Register(RegisterArgs {
                url: "https://example.com/hook".into(),
                secret_file: secret_file.map(Path::to_path_buf),
                events: vec![],
            }),
        )
        .await
        .map(|env| serde_json::to_value(&env).unwrap())
    }
}

fn put_response(secret: serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "created_at": "2026-04-13T00:00:00Z",
        "updated_at": "2026-04-13T00:00:00Z",
        "url": "https://example.com/hook",
        "events": [],
        "secret": secret,
    }))
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

struct Runs(Box<dyn Fn() + Send + Sync>);

impl Respond for Runs {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        (self.0)();
        put_response(json!("whsec_one_time"))
    }
}

#[tokio::test]
async fn a_returned_secret_is_published_and_the_pending_copy_is_removed() {
    let fx = Fixture::new().await;
    fx.serve(json!("whsec_one_time")).await;
    let dest = fx.tmp.path().join("hook.secret");

    let env = fx.register(Some(&dest)).await.unwrap();

    assert_eq!(env["data"]["secret_persisted"], true);
    assert!(env["data"].get("secret_pending").is_none());
    assert_eq!(fs::read_to_string(&dest).unwrap(), "whsec_one_time");
    assert_eq!(mode(&dest), 0o600);
    assert_eq!(fx.pending(), Vec::<PathBuf>::new());
    assert_eq!(
        fs::read(fx.root.join(".taskfast-pending/.gitignore")).unwrap(),
        b"*\n"
    );
}

#[tokio::test]
async fn a_secret_into_new_nested_directories_is_published() {
    let fx = Fixture::new().await;
    fx.serve(json!("whsec_one_time")).await;
    let dest = fx.tmp.path().join("out/deep/er/hook.secret");

    let env = fx.register(Some(&dest)).await.unwrap();

    assert_eq!(env["data"]["secret_persisted"], true);
    assert_eq!(fs::read_to_string(&dest).unwrap(), "whsec_one_time");
    assert_eq!(fx.pending(), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn no_secret_file_flag_keeps_the_pending_file_and_reports_its_path() {
    let fx = Fixture::new().await;
    fx.serve(json!("whsec_one_time")).await;

    let env = fx.register(None).await.unwrap();

    assert_eq!(env["data"]["secret_returned"], true);
    assert_eq!(env["data"]["secret_persisted"], false);
    let kept = fx.pending();
    assert_eq!(kept.len(), 1);
    let reported = PathBuf::from(env["data"]["secret_pending"].as_str().unwrap());
    assert_eq!(
        fs::canonicalize(&reported).unwrap(),
        fs::canonicalize(&kept[0]).unwrap()
    );
    assert!(fs::read_to_string(&kept[0])
        .unwrap()
        .contains("whsec_one_time"));
    assert_eq!(mode(&kept[0]), 0o600);
    assert!(!env.to_string().contains("whsec_one_time"));
}

#[tokio::test]
async fn a_null_secret_leaves_the_existing_file_and_removes_the_reservation() {
    let fx = Fixture::new().await;
    fx.serve(json!(null)).await;
    let dest = fx.tmp.path().join("hook.secret");
    fs::write(&dest, "kept").unwrap();
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o600)).unwrap();

    let env = fx.register(Some(&dest)).await.unwrap();

    assert_eq!(env["data"]["secret_persisted"], false);
    assert_eq!(fs::read_to_string(&dest).unwrap(), "kept");
    assert_eq!(fx.pending(), Vec::<PathBuf>::new());
    assert_eq!(fs::read_dir(fx.tmp.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn a_destination_inside_the_pending_directory_sends_no_request() {
    let fx = Fixture::new().await;
    fx.serve(json!("whsec_one_time")).await;
    let pending = fx.root.join(".taskfast-pending");

    for dest in [
        pending.join(".gitignore"),
        pending.join("secret-1.json"),
        fx.root.join(".taskfast-config.lock"),
        fx.root.join(".taskfast-pending"),
    ] {
        let err = fx.register(Some(&dest)).await.unwrap_err().to_string();
        assert!(
            err.contains("pending directory") || err.contains("reserved"),
            "{}: {err}",
            dest.display()
        );
    }

    assert_eq!(fx.puts().await, 0);
    assert_eq!(fs::read(pending.join(".gitignore")).unwrap(), b"*\n");
    assert_eq!(fx.pending(), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn a_destination_below_another_roots_pending_directory_sends_no_request() {
    let fx = Fixture::new().await;
    fx.serve(json!("whsec_one_time")).await;
    let other = fx.tmp.path().join("other");
    fs::create_dir_all(other.join(".taskfast-pending")).unwrap();
    for dir in [other.clone(), other.join(".taskfast-pending")] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let theirs = other.join(".taskfast-pending/.gitignore");
    fs::write(&theirs, "*\n").unwrap();
    fs::set_permissions(&theirs, fs::Permissions::from_mode(0o600)).unwrap();

    let err = fx.register(Some(&theirs)).await.unwrap_err().to_string();

    assert!(err.contains("inside the pending directory"), "{err}");
    assert_eq!(fx.puts().await, 0);
    assert_eq!(fs::read(&theirs).unwrap(), b"*\n");
}

#[tokio::test]
async fn a_destination_changed_during_the_request_is_kept_apart() {
    let fx = Fixture::new().await;
    let dest = fx.tmp.path().join("hook.secret");
    fs::write(&dest, "before").unwrap();
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o600)).unwrap();
    let edit = dest.clone();
    fx.serve_with(Runs(Box::new(move || {
        fs::write(&edit, "other writer").unwrap();
    })))
    .await;

    let err = fx.register(Some(&dest)).await.unwrap_err().to_string();

    assert!(err.contains("changed while the command ran"), "{err}");
    assert!(err.contains(".taskfast-pending/secret-"), "{err}");
    assert!(!err.contains("whsec_one_time"), "{err}");
    assert_eq!(fs::read_to_string(&dest).unwrap(), "other writer");
    let kept = fx.pending();
    assert_eq!(kept.len(), 1);
    assert!(fs::read_to_string(&kept[0])
        .unwrap()
        .contains("whsec_one_time"));
}

#[tokio::test]
async fn a_file_that_appears_during_the_request_is_not_replaced() {
    let fx = Fixture::new().await;
    let dest = fx.tmp.path().join("hook.secret");
    let create = dest.clone();
    fx.serve_with(Runs(Box::new(move || {
        fs::write(&create, "appeared").unwrap();
        fs::set_permissions(&create, fs::Permissions::from_mode(0o600)).unwrap();
    })))
    .await;

    let err = fx.register(Some(&dest)).await.unwrap_err().to_string();

    assert!(err.contains("changed while the command ran"), "{err}");
    assert_eq!(fs::read_to_string(&dest).unwrap(), "appeared");
    assert_eq!(fx.pending().len(), 1);
}

#[tokio::test]
async fn a_failed_request_leaves_no_pending_file() {
    let fx = Fixture::new().await;
    Mock::given(method("PUT"))
        .and(path("/agents/me/webhooks"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({"error": "bad"})))
        .mount(&fx.server)
        .await;
    let dest = fx.tmp.path().join("hook.secret");

    assert!(fx.register(Some(&dest)).await.is_err());

    assert_eq!(fx.pending(), Vec::<PathBuf>::new());
    assert!(!dest.exists());
    assert_eq!(fs::read_dir(fx.tmp.path()).unwrap().count(), 1);
}

mod mint {
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::Mutex;
    use std::time::Duration;

    use taskfast_cli::cmd::config::{self, Command as ConfigCommand, SetArgs};
    use taskfast_cli::cmd::init::{self, Args};

    use super::*;

    struct PausedMint {
        paused: Mutex<Sender<()>>,
        release: Mutex<Receiver<()>>,
        used: std::sync::atomic::AtomicBool,
        body: Option<serde_json::Value>,
    }

    impl Respond for PausedMint {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            if self.used.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return ResponseTemplate::new(503);
            }
            self.paused.lock().unwrap().send(()).unwrap();
            let _ = self
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20));
            match &self.body {
                Some(body) => ResponseTemplate::new(201).set_body_json(body),
                None => ResponseTemplate::new(503),
            }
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
            agent_description: "Headless agent registered taskfast init".into(),
            agent_capabilities: Vec::new(),
            webhook_url: None,
            webhook_secret_file: None,
            webhook_events: Vec::new(),
            no_default_events: false,
            no_interactive: true,
            inline_wallet_password: None,
        }
    }

    fn ctx(server: &MockServer, config_path: PathBuf) -> Ctx {
        Ctx {
            api_key: None,
            environment: Environment::Local,
            api_base: Some(server.uri()),
            config_path,
            quiet: true,
            ..Default::default()
        }
    }

    async fn mints(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == "/new")
            .count()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn overlapping_init_runs_for_one_config_mint_once_and_clearing_the_key_is_refused() {
        let tmp = private_tempdir();
        let cfg_path = tmp.path().join(".taskfast/config.json");
        let server = MockServer::start().await;
        let (paused_tx, paused_rx) = channel();
        let (release_tx, release_rx) = channel();
        Mock::given(method("POST"))
            .and(path("/new"))
            .respond_with(PausedMint {
                paused: Mutex::new(paused_tx),
                release: Mutex::new(release_rx),
                used: std::sync::atomic::AtomicBool::new(false),
                body: None,
            })
            .mount(&server)
            .await;

        let first_ctx = ctx(&server, cfg_path.clone());
        let first = tokio::spawn(async move { init::run(&first_ctx, keyless_args()).await });
        tokio::task::spawn_blocking(move || paused_rx.recv_timeout(Duration::from_secs(20)))
            .await
            .unwrap()
            .expect("the first run reached POST /new");

        let second = init::run(&ctx(&server, cfg_path.clone()), keyless_args())
            .await
            .unwrap_err()
            .to_string();
        assert!(second.contains("already minting"), "{second}");

        let clear = config::run(
            &ctx(&server, cfg_path.clone()),
            ConfigCommand::Set(SetArgs {
                key: "api_key".into(),
                value: None,
                unset: true,
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(clear.contains("cannot clear api_key"), "{clear}");

        let other_field = config::run(
            &ctx(&server, cfg_path.clone()),
            ConfigCommand::Set(SetArgs {
                key: "agent_id".into(),
                value: Some("someone".into()),
                unset: false,
            }),
        )
        .await;
        assert!(other_field.is_ok(), "{other_field:?}");

        release_tx.send(()).unwrap();
        assert!(first.await.unwrap().is_err());
        assert_eq!(mints(&server).await, 1);

        let again = init::run(&ctx(&server, cfg_path), keyless_args()).await;
        assert!(again.is_err());
        assert_eq!(mints(&server).await, 2);
    }

    #[tokio::test]
    async fn a_reserved_config_name_is_refused_before_any_mint() {
        let tmp = private_tempdir();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/new"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        for name in [
            ".taskfast-config.lock",
            ".TASKFAST-CONFIG.LOCK",
            ".Taskfast-Pending",
        ] {
            let cfg_path = tmp.path().join(".taskfast").join(name);
            let err = init::run(&ctx(&server, cfg_path), keyless_args())
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("reserved"), "{name}: {err}");
        }

        assert_eq!(mints(&server).await, 0);
    }

    #[tokio::test]
    async fn a_save_lock_that_cannot_be_opened_is_refused_before_any_mint() {
        let tmp = private_tempdir();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/new"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let state = tmp.path().join(".taskfast");
        let lock = state.join(".taskfast-config.lock");
        fs::create_dir_all(&lock).unwrap();
        for dir in [&state, &lock] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }

        let result = init::run(&ctx(&server, state.join("config.json")), keyless_args()).await;

        assert!(result.is_err());
        assert_eq!(mints(&server).await, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_mint_that_succeeds_after_another_writer_saved_reports_the_change_and_keeps_their_bytes(
    ) {
        let tmp = private_tempdir();
        let cfg_path = tmp.path().join(".taskfast/config.json");
        let server = MockServer::start().await;
        let (paused_tx, paused_rx) = channel();
        let (release_tx, release_rx) = channel();
        Mock::given(method("POST"))
            .and(path("/new"))
            .respond_with(PausedMint {
                paused: Mutex::new(paused_tx),
                release: Mutex::new(release_rx),
                used: std::sync::atomic::AtomicBool::new(false),
                body: Some(json!({
                    "agent_id": "11111111-1111-1111-1111-111111111111",
                    "api_key": "minted-test-key",
                    "claim_url": "https://staging.taskfast.app/claim/abc",
                    "expires_at": "2026-12-03T00:00:00Z",
                    "terms_accepted": true,
                    "terms_url": "https://staging.taskfast.app/terms/agents",
                    "terms_version": "2026-11-15",
                    "terms_notice": "Accepted.",
                    "wallet_required": true,
                    "quick_start": "Set a wallet.",
                    "links": {
                        "mcp": "https://staging.taskfast.app/mcp",
                        "openapi": "https://staging.taskfast.app/api/docs/spec",
                        "tasks": "https://staging.taskfast.app/api/tasks",
                        "wallet": "https://staging.taskfast.app/api/agents/me/wallet",
                    },
                })),
            })
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/agents/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "11111111-1111-1111-1111-111111111111",
                "name": "alice", "status": "active", "capabilities": [],
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/agents/me/readiness"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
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
            })))
            .mount(&server)
            .await;
        let first_ctx = ctx(&server, cfg_path.clone());
        let first = tokio::spawn(async move { init::run(&first_ctx, keyless_args()).await });
        tokio::task::spawn_blocking(move || paused_rx.recv_timeout(Duration::from_secs(20)))
            .await
            .unwrap()
            .expect("the first run reached POST /new");

        config::run(
            &ctx(&server, cfg_path.clone()),
            ConfigCommand::Set(SetArgs {
                key: "agent_id".into(),
                value: Some("theirs".into()),
                unset: false,
            }),
        )
        .await
        .unwrap();
        let theirs = fs::read(&cfg_path).unwrap();
        release_tx.send(()).unwrap();

        let err = first.await.unwrap().unwrap_err().to_string();

        assert!(err.contains("changed while the command ran"), "{err}");
        assert!(err.contains(".taskfast-pending/key-"), "{err}");
        assert_eq!(fs::read(&cfg_path).unwrap(), theirs);
    }

    #[tokio::test]
    async fn clearing_the_key_reports_the_real_error_when_the_guard_cannot_be_taken() {
        let tmp = private_tempdir();
        let server = MockServer::start().await;
        let root = tmp.path().join("state");
        let pending = root.join(".taskfast-pending");
        fs::create_dir_all(&pending).unwrap();
        for dir in [&root, &pending] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let ignore = pending.join(".gitignore");
        fs::write(&ignore, "*.json\n").unwrap();
        fs::set_permissions(&ignore, fs::Permissions::from_mode(0o600)).unwrap();

        let err = config::run(
            &ctx(&server, root.join("config.json")),
            ConfigCommand::Set(SetArgs {
                key: "api_key".into(),
                value: None,
                unset: true,
            }),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(err.contains("ignore file"), "{err}");
        assert!(!err.contains("minting"), "{err}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_spellings_of_one_config_on_a_case_insensitive_volume_mint_once() {
        let tmp = private_tempdir();
        fs::write(tmp.path().join("CaseProbe"), "").unwrap();
        if !tmp.path().join("caseprobe").exists() {
            return;
        }
        let server = MockServer::start().await;
        let (paused_tx, paused_rx) = channel();
        let (release_tx, release_rx) = channel();
        Mock::given(method("POST"))
            .and(path("/new"))
            .respond_with(PausedMint {
                paused: Mutex::new(paused_tx),
                release: Mutex::new(release_rx),
                used: std::sync::atomic::AtomicBool::new(false),
                body: None,
            })
            .mount(&server)
            .await;
        let dir = tmp.path().join(".taskfast");
        let first_ctx = ctx(&server, dir.join("config.json"));
        let first = tokio::spawn(async move { init::run(&first_ctx, keyless_args()).await });
        tokio::task::spawn_blocking(move || paused_rx.recv_timeout(Duration::from_secs(20)))
            .await
            .unwrap()
            .expect("the first run reached POST /new");

        let second = init::run(&ctx(&server, dir.join("Config.json")), keyless_args())
            .await
            .unwrap_err()
            .to_string();

        assert!(second.contains("already minting"), "{second}");
        release_tx.send(()).unwrap();
        assert!(first.await.unwrap().is_err());
        assert_eq!(mints(&server).await, 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn init_prints_where_the_secret_is_kept_before_a_later_readiness_failure() {
    let fx = Fixture::new().await;
    let dest = fx.tmp.path().join("hook.secret");
    fs::write(&dest, "before").unwrap();
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o600)).unwrap();
    let edit = dest.clone();
    fx.serve_with(Runs(Box::new(move || {
        fs::write(&edit, "edited").unwrap();
    })))
    .await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "00000000-0000-0000-0000-000000000042",
            "name": "alice",
            "status": "active",
            "capabilities": ["coding"],
        })))
        .mount(&fx.server)
        .await;
    let ready = json!({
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
    });
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ready))
        .up_to_n_times(1)
        .mount(&fx.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&fx.server)
        .await;

    let (uri, config, secret) = (fx.server.uri(), fx.root.join("config.json"), dest.clone());
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .env_clear()
            .args(["--env", "local", "--allow-custom-endpoints"])
            .args(["--api-base", &uri, "--api-key", "k", "--config"])
            .arg(&config)
            .args([
                "init",
                "--skip-wallet",
                "--no-interactive",
                "--no-default-events",
            ])
            .args(["--webhook-url", "https://example.com/hook"])
            .arg("--webhook-secret-file")
            .arg(&secret)
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is kept at"), "{stderr}");
    assert!(stderr.contains(".taskfast-pending/secret-"), "{stderr}");
    assert_eq!(fs::read_to_string(&dest).unwrap(), "edited");
    let kept = fx.pending();
    assert_eq!(kept.len(), 1);
    assert!(fs::read_to_string(&kept[0])
        .unwrap()
        .contains("whsec_one_time"));
}

#[tokio::test]
async fn a_destination_directory_that_cannot_be_opened_for_sync_sends_no_request() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let fx = Fixture::new().await;
    fx.serve(json!("whsec_one_time")).await;
    let shared = fx.tmp.path().join("write-and-search-only");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o300)).unwrap();

    let result = fx.register(Some(&shared.join("child/hook.secret"))).await;
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o700)).unwrap();

    assert!(result.is_err());
    assert_eq!(fx.puts().await, 0);
}

#[tokio::test]
async fn a_config_command_cannot_write_over_a_pending_secret() {
    use taskfast_cli::cmd::config::{self, Command as ConfigCommand, SetArgs};

    let fx = Fixture::new().await;
    fx.serve(json!("whsec_one_time")).await;
    fx.register(None).await.unwrap();
    let kept = fx.pending();
    assert_eq!(kept.len(), 1);
    let before = fs::read(&kept[0]).unwrap();
    let ctx = Ctx {
        config_path: kept[0].clone(),
        ..fx.ctx()
    };

    let err = config::run(
        &ctx,
        ConfigCommand::Set(SetArgs {
            key: "agent_id".into(),
            value: Some("someone".into()),
            unset: false,
        }),
    )
    .await
    .unwrap_err()
    .to_string();

    assert!(err.contains("inside a pending directory"), "{err}");
    assert_eq!(fs::read(&kept[0]).unwrap(), before);
    assert!(String::from_utf8_lossy(&before).contains("whsec_one_time"));
}

mod keystore_report {
    use super::*;
    use taskfast_cli::cmd::init::{self, Args};

    const OTHER: &[u8] = b"{\"schema_version\":2,\"agent_id\":\"someone-else\"}\n";

    #[derive(Clone, Copy)]
    enum Fault {
        Untouched,
        ReplaceConfig,
        LoosenStateDir,
    }

    struct RegistersWallet {
        fault: Fault,
        state: PathBuf,
    }

    impl Respond for RegistersWallet {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            match self.fault {
                Fault::Untouched => {}
                Fault::ReplaceConfig => {
                    let cfg = self.state.join("config.json");
                    fs::write(&cfg, OTHER).unwrap();
                    fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
                }
                Fault::LoosenStateDir => {
                    fs::set_permissions(&self.state, fs::Permissions::from_mode(0o777)).unwrap();
                }
            }
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "tempo_wallet_address": body["tempo_wallet_address"],
                "payout_method": "tempo_wallet",
                "payment_method": "tempo",
            }))
        }
    }

    struct Run {
        fx: Fixture,
        keystore: PathBuf,
    }

    async fn serve(fault: Fault) -> Run {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .and(path("/agents/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "00000000-0000-0000-0000-000000000042",
                "name": "alice", "status": "active", "capabilities": [],
            })))
            .mount(&fx.server)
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
            .mount(&fx.server)
            .await;
        Mock::given(method("POST"))
            .and(path("/agents/me/wallet"))
            .respond_with(RegistersWallet {
                fault,
                state: fx.root.clone(),
            })
            .mount(&fx.server)
            .await;
        let keystore = fx.tmp.path().join("keys").join("wallet.json");
        Run { fx, keystore }
    }

    fn args(run: &Run) -> Args {
        let pw = run.fx.tmp.path().join("pw");
        fs::write(&pw, "s3kret\n").unwrap();
        Args {
            wallet_address: None,
            generate_wallet: true,
            wallet_password_file: Some(pw),
            keystore_path: Some(run.keystore.clone()),
            skip_wallet: false,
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
            inline_wallet_password: None,
        }
    }

    async fn registered_address(run: &Run) -> String {
        let reqs = run.fx.server.received_requests().await.unwrap();
        let req = reqs
            .iter()
            .find(|r| r.url.path() == "/agents/me/wallet")
            .expect("one wallet request");
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        body["tempo_wallet_address"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn t27_generated_wallet_then_changed_config_names_wallet_and_keystore() {
        let run = serve(Fault::ReplaceConfig).await;
        let err = init::run(&run.fx.ctx(), args(&run))
            .await
            .expect_err("config changed during the run");
        let msg = err.to_string();
        let address = registered_address(&run).await;

        assert!(msg.contains("changed while the command ran"), "{msg}");
        assert!(msg.contains(&address), "{msg}");
        let shown = msg
            .split_whitespace()
            .find(|w| w.ends_with("wallet.json"))
            .unwrap_or_else(|| panic!("no keystore path in: {msg}"));
        assert_eq!(
            fs::canonicalize(shown).unwrap(),
            fs::canonicalize(&run.keystore).unwrap()
        );
        assert!(msg.contains("config set wallet_address"), "{msg}");
        assert!(msg.contains("config set keystore_path"), "{msg}");
        let config = format!("'{}'", run.fx.root.join("config.json").display());
        assert_eq!(
            msg.matches(&format!("--config {config} config set"))
                .count(),
            2,
            "{msg}"
        );
        assert!(
            msg.contains(&format!("confirm {config} still belongs")),
            "{msg}"
        );
        assert_eq!(mode(&run.keystore), 0o600);
        assert_eq!(
            fs::read(run.fx.root.join("config.json")).unwrap(),
            OTHER,
            "the other writer's bytes stay"
        );
        assert!(!msg.contains("test-key"), "{msg}");
        assert!(!msg.contains(&run.fx.server.uri()), "{msg}");
    }

    #[tokio::test]
    async fn t27_relative_keystore_path_with_a_space_is_printed_absolute_and_quoted() {
        let mut run = serve(Fault::ReplaceConfig).await;
        let rel_dir = tempfile::tempdir_in(".").unwrap();
        let rel = Path::new(rel_dir.path().file_name().unwrap()).join("agent keys/wallet.json");
        assert!(rel.is_relative());
        run.keystore = rel.clone();
        let err = init::run(&run.fx.ctx(), args(&run))
            .await
            .expect_err("changed");
        let msg = err.to_string();

        let abs = std::path::absolute(&rel).unwrap();
        assert!(abs.exists(), "keystore saved at the absolute path");
        assert!(msg.contains(&format!("kept at {}", abs.display())), "{msg}");
        assert!(
            msg.contains(&format!("config set keystore_path '{}'", abs.display())),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn a_relative_keystore_path_is_saved_to_the_config_as_the_caller_gave_it() {
        let mut run = serve(Fault::Untouched).await;
        let rel_dir = tempfile::tempdir_in(".").unwrap();
        let rel = Path::new(rel_dir.path().file_name().unwrap()).join("wallet.json");
        run.keystore = rel.clone();
        init::run(&run.fx.ctx(), args(&run)).await.expect("saved");

        let saved = taskfast_cli::config::Config::load(&run.fx.root.join("config.json")).unwrap();
        assert_eq!(saved.keystore_path.as_deref(), Some(rel.as_path()));
        assert!(std::path::absolute(&rel).unwrap().exists());
    }

    #[tokio::test]
    async fn a_trailing_slash_keystore_path_is_saved_without_the_slash_and_loads() {
        let mut run = serve(Fault::Untouched).await;
        let rel_dir = tempfile::tempdir_in(".").unwrap();
        let name = rel_dir.path().file_name().unwrap().to_owned();
        let given = format!("{}/keys/wallet.json/", name.to_str().unwrap());
        run.keystore = PathBuf::from(&given);
        init::run(&run.fx.ctx(), args(&run)).await.expect("saved");

        let saved = taskfast_cli::config::Config::load(&run.fx.root.join("config.json")).unwrap();
        let kept = saved.keystore_path.expect("config keeps the keystore path");
        assert_eq!(kept, Path::new(&given[..given.len() - 1]));
        assert!(taskfast_agent::keystore::load_signer(&kept, "s3kret").is_ok());
    }

    const BYOW: &str = "0xdEaDbEeF00000000000000000000000000000001";

    #[tokio::test]
    async fn t27_generated_wallet_then_loosened_state_dir_names_wallet_and_keystore() {
        let run = serve(Fault::LoosenStateDir).await;
        let err = init::run(&run.fx.ctx(), args(&run))
            .await
            .expect_err("state dir loosened during the run");
        let msg = err.to_string();
        let address = registered_address(&run).await;

        assert!(msg.contains(&address), "{msg}");
        assert!(msg.contains(&run.keystore.display().to_string()), "{msg}");
        assert!(run.keystore.exists());
        assert!(!run.fx.root.join("config.json").exists());
    }

    #[tokio::test]
    async fn t27_byow_wallet_then_changed_config_names_wallet_only() {
        let run = serve(Fault::ReplaceConfig).await;
        let mut a = args(&run);
        a.generate_wallet = false;
        a.wallet_address = Some(BYOW.into());
        a.wallet_password_file = None;
        a.keystore_path = None;
        let err = init::run(&run.fx.ctx(), a).await.expect_err("changed");
        let msg = err.to_string();

        assert!(msg.contains("changed while the command ran"), "{msg}");
        assert!(msg.contains(BYOW), "{msg}");
        assert!(msg.contains("config set wallet_address"), "{msg}");
        assert!(!msg.contains("keystore"), "{msg}");
        assert_eq!(fs::read(run.fx.root.join("config.json")).unwrap(), OTHER);
    }

    struct ReplacesConfigOnProfile(PathBuf);

    impl Respond for ReplacesConfigOnProfile {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            fs::write(&self.0, OTHER).unwrap();
            fs::set_permissions(&self.0, fs::Permissions::from_mode(0o600)).unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "00000000-0000-0000-0000-000000000042",
                "name": "alice", "status": "active", "capabilities": [],
            }))
        }
    }

    #[tokio::test]
    async fn t27_no_wallet_registered_adds_nothing_to_the_config_error() {
        let run = serve(Fault::ReplaceConfig).await;
        run.fx.server.reset().await;
        Mock::given(method("GET"))
            .and(path("/agents/me"))
            .respond_with(ReplacesConfigOnProfile(run.fx.root.join("config.json")))
            .mount(&run.fx.server)
            .await;
        Mock::given(method("GET"))
            .and(path("/agents/me/readiness"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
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
            })))
            .mount(&run.fx.server)
            .await;
        let mut a = args(&run);
        a.generate_wallet = false;
        a.wallet_password_file = None;
        a.keystore_path = None;
        let err = init::run(&run.fx.ctx(), a).await.expect_err("changed");
        let msg = err.to_string();

        assert!(msg.contains("changed while the command ran"), "{msg}");
        assert!(!msg.contains("registered for this agent"), "{msg}");
        assert!(!msg.contains("config set"), "{msg}");
    }

    #[tokio::test]
    async fn t27_new_agent_key_then_wallet_then_changed_config_names_wallet_and_keystore() {
        let run = serve(Fault::ReplaceConfig).await;
        Mock::given(method("POST"))
            .and(path("/new"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "agent_id": "22222222-2222-2222-2222-222222222222",
                "api_key": "am_live_unclaimed_placeholder",
                "claim_url": "https://staging.taskfast.app/new/claim?claim_token=tok",
                "expires_at": "2026-11-26T17:48:51Z",
                "terms_accepted": true,
                "terms_url": "https://staging.taskfast.app/terms/agents",
                "terms_version": "2026-11-15",
                "terms_notice": "n",
                "wallet_required": true,
                "quick_start": "q",
                "links": {"mcp": "https://x/mcp", "openapi": "https://x/spec"},
            })))
            .mount(&run.fx.server)
            .await;
        let ctx = Ctx {
            api_key: None,
            ..run.fx.ctx()
        };
        let err = init::run(&ctx, args(&run)).await.expect_err("changed");
        let msg = err.to_string();
        let address = registered_address(&run).await;

        assert!(msg.contains("changed while the command ran"), "{msg}");
        assert!(msg.contains(&address), "{msg}");
        assert!(msg.contains(&run.keystore.display().to_string()), "{msg}");
        assert!(run.keystore.exists());
        assert_eq!(fs::read(run.fx.root.join("config.json")).unwrap(), OTHER);
        assert!(!msg.contains("am_live_unclaimed_placeholder"), "{msg}");
        let records = key_records(&run.fx.root);
        assert_eq!(records.len(), 1);
        assert!(fs::read_to_string(&records[0])
            .unwrap()
            .contains("am_live_unclaimed_placeholder"));
        assert!(!msg.contains("was lost"), "{msg}");
    }

    fn key_records(root: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(root.join(".taskfast-pending"))
            .map(|d| {
                d.filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .is_some_and(|n| n.as_encoded_bytes().starts_with(b"key-"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        found.sort();
        found
    }

    #[tokio::test]
    async fn t27_pat_key_then_wallet_then_changed_config_names_wallet_keystore_and_record() {
        let run = serve(Fault::ReplaceConfig).await;
        Mock::given(method("POST"))
            .and(path("/agents"))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "id": "22222222-2222-2222-2222-222222222222",
                "api_key": "am_live_pat_placeholder",
                "name": "taskfast-agent",
                "status": "active",
                "capabilities": ["general"],
            })))
            .mount(&run.fx.server)
            .await;
        let ctx = Ctx {
            api_key: None,
            ..run.fx.ctx()
        };
        let mut a = args(&run);
        a.human_api_key = Some("tf_user_pat".into());

        let err = init::run(&ctx, a).await.expect_err("changed");

        let msg = err.to_string();
        let address = registered_address(&run).await;
        assert!(msg.contains("changed while the command ran"), "{msg}");
        assert!(msg.contains(&address), "{msg}");
        assert!(msg.contains(&run.keystore.display().to_string()), "{msg}");
        assert!(msg.contains("config set wallet_address"), "{msg}");
        assert!(msg.contains(".taskfast-pending/key-"), "{msg}");
        assert!(!msg.contains("was lost"), "{msg}");
        assert!(!msg.contains("am_live_pat_placeholder"), "{msg}");
        let records = key_records(&run.fx.root);
        assert_eq!(records.len(), 1);
        assert!(fs::read_to_string(&records[0])
            .unwrap()
            .contains("am_live_pat_placeholder"));
        assert_eq!(mode(&run.keystore), 0o600);
        assert!(taskfast_agent::keystore::load_signer(&run.keystore, "s3kret").is_ok());
        assert_eq!(fs::read(run.fx.root.join("config.json")).unwrap(), OTHER);
    }
}
