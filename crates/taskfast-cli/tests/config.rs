// SPDX-License-Identifier: MIT
//! E2E sanity: `config set` then `config show` round-trips through the
//! same JSON file, and redaction survives that round-trip.

use taskfast_cli::cmd::config::{run, Command, SetArgs, ShowArgs};
use taskfast_cli::cmd::Ctx;
use taskfast_cli::{Envelope, Environment};

mod common;
use common::private_tempdir;

fn ctx_for(path: std::path::PathBuf) -> Ctx {
    Ctx {
        api_key: None,
        environment: Environment::Local,
        api_base: None,
        config_path: path,
        dry_run: false,
        quiet: true,
        ..Default::default()
    }
}

fn env_value(e: &Envelope) -> serde_json::Value {
    serde_json::to_value(e).expect("serialize envelope")
}

#[tokio::test]
async fn set_then_show_roundtrips_and_redacts_api_key() {
    let tmp = private_tempdir();
    let path = tmp.path().join(".taskfast").join("config.json");
    let ctx = ctx_for(path.clone());

    // Write two fields — one secret, one not. Test-fixture key uses the
    // `tk_test_` prefix so gitleaks doesn't flag the diff as a real key.
    for (k, v) in [
        ("api_key", "tk_test_roundtrip9999"),
        ("wallet_address", "0xfeed"),
    ] {
        run(
            &ctx,
            Command::Set(SetArgs {
                key: k.into(),
                value: Some(v.into()),
                unset: false,
            }),
        )
        .await
        .unwrap();
    }

    // Show with default (redacted) api_key.
    let env = run(&ctx, Command::Show(ShowArgs { reveal: false }))
        .await
        .unwrap();
    let v = env_value(&env);
    assert_eq!(v["data"]["config"]["api_key"], "***9999");
    assert_eq!(v["data"]["config"]["wallet_address"], "0xfeed");
    assert_eq!(v["data"]["path"], path.display().to_string());

    // Show --reveal prints the full key.
    let env = run(&ctx, Command::Show(ShowArgs { reveal: true }))
        .await
        .unwrap();
    let v = env_value(&env);
    assert_eq!(v["data"]["config"]["api_key"], "tk_test_roundtrip9999");
}

#[tokio::test]
async fn path_before_and_after_creation() {
    let tmp = private_tempdir();
    let path = tmp.path().join(".taskfast").join("config.json");
    let ctx = ctx_for(path.clone());

    let env = run(&ctx, Command::Path).await.unwrap();
    let v = env_value(&env);
    assert_eq!(v["data"]["exists"], false);

    run(
        &ctx,
        Command::Set(SetArgs {
            key: "wallet_address".into(),
            value: Some("0xfeed".into()),
            unset: false,
        }),
    )
    .await
    .unwrap();

    let env = run(&ctx, Command::Path).await.unwrap();
    let v = env_value(&env);
    assert_eq!(v["data"]["exists"], true);
    assert_eq!(v["data"]["path"], path.display().to_string());
}

/// Runs the real binary with `TASKFAST_*` cleared so the host env cannot leak in.
fn taskfast(tmp: &std::path::Path, args: &[&str]) -> std::process::Output {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
    for (k, _) in std::env::vars() {
        if k.starts_with("TASKFAST_") {
            cmd.env_remove(k);
        }
    }
    cmd.current_dir(tmp)
        .arg("--no-trace")
        .arg("--config")
        .arg(tmp.join(".taskfast/config.json"))
        .args(args)
        .output()
        .expect("run taskfast")
}

fn write_config(tmp: &std::path::Path, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp.join(".taskfast");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

const V1: &str = r#"{"schema_version":1,"api_base":"https://x","network":"testnet","wallet_address":"0xfeed","worker_label":"nightly"}"#;

#[cfg(unix)]
#[test]
fn config_migrate_through_binary_rewrites_a_v1_config() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = private_tempdir();
    let path = write_config(tmp.path(), V1);

    let out = taskfast(tmp.path(), &["config", "migrate"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(env["ok"], true);
    assert_eq!(
        env["data"]["removed"],
        serde_json::json!(["api_base", "network"])
    );

    let on_disk: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(on_disk.get("api_base").is_none() && on_disk.get("network").is_none());
    assert_eq!(on_disk["schema_version"], 2);
    assert_eq!(on_disk["wallet_address"], "0xfeed");
    assert_eq!(on_disk["worker_label"], "nightly", "unknown fields survive");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let show = taskfast(tmp.path(), &["config", "show"]);
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stdout)
    );
}

#[cfg(unix)]
#[test]
fn legacy_config_still_blocks_every_other_command_through_binary() {
    let tmp = private_tempdir();
    let path = write_config(tmp.path(), V1);

    let out = taskfast(tmp.path(), &["config", "show"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stdout).contains("taskfast config migrate"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), V1);
}

#[cfg(unix)]
#[test]
fn config_migrate_through_binary_rejects_malformed_json() {
    let tmp = private_tempdir();
    let path = write_config(tmp.path(), "{ not json");

    let out = taskfast(tmp.path(), &["config", "migrate"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
}

#[cfg(unix)]
#[test]
fn config_migrate_refuses_a_config_from_a_newer_schema_and_leaves_it_alone() {
    let tmp = private_tempdir();
    let newer = r#"{"schema_version":3,"network":"testnet","v3_only":"keep"}"#;
    let path = write_config(tmp.path(), newer);

    let out = taskfast(tmp.path(), &["config", "migrate"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stdout).contains("schema_version 3"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
}

#[cfg(unix)]
#[test]
fn config_migrate_reads_a_piped_config_once() {
    use std::io::Write;
    use std::process::Stdio;
    let tmp = private_tempdir();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
    for (k, _) in std::env::vars() {
        if k.starts_with("TASKFAST_") {
            cmd.env_remove(k);
        }
    }
    let mut child = cmd
        .current_dir(tmp.path())
        .args([
            "--no-trace",
            "--config",
            "/dev/stdin",
            "--dry-run",
            "config",
            "migrate",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(V1.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        env["data"]["removed"],
        serde_json::json!(["api_base", "network"])
    );
    assert_eq!(env["data"]["written"], false);
}

#[cfg(unix)]
#[test]
fn config_migrate_reports_the_environment_of_the_file_being_migrated() {
    let tmp = private_tempdir();
    write_config(
        tmp.path(),
        r#"{"schema_version":1,"network":"testnet","environment":"staging"}"#,
    );

    let out = taskfast(tmp.path(), &["--dry-run", "config", "migrate"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(env["environment"], "staging");

    let out = taskfast(
        tmp.path(),
        &["--env", "local", "--dry-run", "config", "migrate"],
    );
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(env["environment"], "local", "--env still wins");
}

#[cfg(unix)]
#[test]
fn config_migrate_keeps_unknown_numbers_byte_exact() {
    let tmp = private_tempdir();
    let path = write_config(
        tmp.path(),
        r#"{"schema_version":1,"network":"testnet","future_id":18446744073709551617}"#,
    );

    let out = taskfast(tmp.path(), &["config", "migrate"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("18446744073709551617"), "{text}");
    assert!(!text.contains("network"), "{text}");
}

#[cfg(unix)]
#[test]
fn config_migrate_writes_an_array_config_as_a_version_2_object() {
    let tmp = private_tempdir();
    let path = write_config(tmp.path(), "[1]");

    let out = taskfast(tmp.path(), &["config", "migrate"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let on_disk: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(on_disk["schema_version"], 2);
}

#[cfg(unix)]
#[test]
fn config_migrate_refuses_a_newer_array_config() {
    let tmp = private_tempdir();
    let path = write_config(tmp.path(), "[3]");

    let out = taskfast(tmp.path(), &["config", "migrate"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[3]");
}

#[cfg(unix)]
#[test]
fn config_migrate_refuses_to_replace_a_config_that_changed_after_it_was_read() {
    use taskfast_cli::cmd::config::migrate_with;
    use taskfast_cli::config::Config;
    let tmp = private_tempdir();
    let path = write_config(tmp.path(), V1);
    let (_, input) = Config::load_for_migrate(&path).unwrap();

    let newer = r#"{"schema_version":2,"wallet_address":"0xnew"}"#;
    std::fs::write(&path, newer).unwrap();

    assert!(migrate_with(&ctx_for(path.clone()), input).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
}

#[tokio::test]
async fn set_refuses_newer_schema_config_and_leaves_it_unchanged() {
    let tmp = private_tempdir();
    let src = r#"{"schema_version":99,"wallet_address":"0xabc","future_field":true}"#;
    let path = write_config(tmp.path(), src);

    for dry_run in [false, true] {
        let mut ctx = ctx_for(path.clone());
        ctx.dry_run = dry_run;
        let err = run(
            &ctx,
            Command::Set(SetArgs {
                key: "wallet_address".into(),
                value: Some("0xfeed".into()),
                unset: false,
            }),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(err.contains("schema_version 99"), "{err}");
        assert!(err.contains("Upgrade"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), src);
    }
}

#[tokio::test]
async fn init_refuses_newer_schema_config_before_any_request_or_keystore() {
    let tmp = private_tempdir();
    let src = r#"{"schema_version":99,"future_field":true}"#;
    write_config(tmp.path(), src);
    let server = wiremock::MockServer::start().await;
    let dir = tmp.path().to_path_buf();
    let base = server.uri();
    let (run_dir, base) = (dir.clone(), base.clone());
    let out = tokio::task::spawn_blocking(move || {
        let dir = run_dir;
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&dir)
            .env_clear()
            .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
            .args(["--api-base", &base, "--api-key", "k"])
            .args(["--config", ".taskfast/config.json"])
            .args(["init", "--generate-wallet", "--no-interactive"])
            .args(["--wallet-password-file", "pw", "--keystore-path"])
            .arg(dir.join("ks.json"))
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("schema_version 99"), "{text}");
    assert!(!dir.join("ks.json").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join(".taskfast/config.json")).unwrap(),
        src
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn init_dry_run_on_newer_schema_config_keeps_read_checks_and_reports_refusal() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let tmp = private_tempdir();
    let src = r#"{"schema_version":99,"future_field":true}"#;
    write_config(tmp.path(), src);
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000042",
            "name": "alice",
            "status": "active",
            "capabilities": ["coding"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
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
    let (dir, base) = (tmp.path().to_path_buf(), server.uri());
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&dir)
            .env_clear()
            .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
            .args(["--api-base", &base, "--api-key", "k", "--dry-run"])
            .args(["--config", ".taskfast/config.json"])
            .args(["init", "--skip-wallet", "--no-interactive"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}{stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
    assert_eq!(v["ok"], true, "{stdout}");
    assert_eq!(v["data"]["config_file"]["would_write"], false, "{stdout}");
    assert!(
        v["data"]["config_file"]["save_error"]
            .as_str()
            .unwrap()
            .contains("schema_version 99"),
        "{stdout}"
    );
    assert!(v["data"]["readiness"].is_object(), "{stdout}");
    assert!(!server.received_requests().await.unwrap().is_empty());
    assert_eq!(
        std::fs::read_to_string(tmp.path().join(".taskfast/config.json")).unwrap(),
        src
    );
}

async fn dry_run_init_on_newer_config(extra: &[&str]) -> (serde_json::Value, String, usize) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let tmp = private_tempdir();
    let src = r#"{"schema_version":99,"future_field":true}"#;
    write_config(tmp.path(), src);
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000042",
            "name": "alice",
            "status": "active",
            "capabilities": ["coding"],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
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
    let pw = tmp.path().join("pw");
    std::fs::write(&pw, "pw\n").unwrap();
    let (dir, base) = (tmp.path().to_path_buf(), server.uri());
    let extra: Vec<String> = extra.iter().map(|s| (*s).to_string()).collect();
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&dir)
            .env_clear()
            .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
            .args(["--api-base", &base, "--api-key", "k", "--dry-run"])
            .args(["--config", ".taskfast/config.json"])
            .args(["init", "--no-interactive"])
            .args(&extra)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}{stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
    assert_eq!(
        std::fs::read_to_string(tmp.path().join(".taskfast/config.json")).unwrap(),
        src
    );
    let posts = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method != wiremock::http::Method::GET)
        .count();
    (v, stdout, posts)
}

#[tokio::test]
async fn init_dry_run_on_newer_schema_config_blocks_the_webhook_step() {
    let (v, stdout, posts) = dry_run_init_on_newer_config(&[
        "--skip-wallet",
        "--webhook-url",
        "https://example.com/hook",
    ])
    .await;
    assert_eq!(v["data"]["webhook"]["status"], "blocked", "{stdout}");
    assert_eq!(
        v["data"]["webhook"]["would_have"], "would_register",
        "{stdout}"
    );
    assert_eq!(
        v["data"]["webhook"]["reason"], v["data"]["config_file"]["save_error"],
        "{stdout}"
    );
    assert!(v["data"]["readiness"].is_object(), "{stdout}");
    assert_eq!(posts, 0, "{stdout}");
}

#[tokio::test]
async fn init_dry_run_on_newer_schema_config_blocks_the_wallet_step_without_a_sample_address() {
    let (v, stdout, _) = dry_run_init_on_newer_config(&[
        "--generate-wallet",
        "--wallet-password-file",
        "pw",
        "--keystore-path",
        "ks.json",
    ])
    .await;
    assert_eq!(v["data"]["wallet"]["status"], "blocked", "{stdout}");
    assert_eq!(
        v["data"]["wallet"]["would_have"], "dry_run_generated",
        "{stdout}"
    );
    assert!(v["data"]["wallet"]["address"].is_null(), "{stdout}");
    assert!(v["data"]["wallet"]["keystore_path"].is_null(), "{stdout}");
    assert_eq!(
        v["data"]["wallet"]["reason"], v["data"]["config_file"]["save_error"],
        "{stdout}"
    );
    assert_eq!(v["data"]["webhook"]["status"], "skipped", "{stdout}");
}

#[tokio::test]
async fn init_dry_run_without_a_key_on_newer_schema_config_blocks_the_agent_action() {
    let tmp = private_tempdir();
    let src = r#"{"schema_version":99,"future_field":true}"#;
    write_config(tmp.path(), src);
    let (dir, base) = (tmp.path().to_path_buf(), "http://127.0.0.1:9".to_string());
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&dir)
            .env_clear()
            .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
            .args(["--api-base", &base, "--dry-run"])
            .args(["--config", ".taskfast/config.json"])
            .args(["init", "--skip-wallet", "--no-interactive"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
    assert_eq!(v["ok"], true, "{stdout}");
    assert_eq!(v["data"]["agent"]["action"], "blocked", "{stdout}");
    assert!(
        v["data"]["agent"]["reason"]
            .as_str()
            .unwrap()
            .contains("schema_version 99"),
        "{stdout}"
    );
    assert_eq!(v["data"]["config_file"]["would_write"], false, "{stdout}");
    assert!(
        v["data"]["config_file"]["save_error"].is_string(),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join(".taskfast/config.json")).unwrap(),
        src
    );
}

fn expected_settings_hex(api_base: &str, config_bytes: &[u8]) -> String {
    let mut input = Vec::with_capacity(8 + api_base.len() + config_bytes.len());
    input.extend_from_slice(&(api_base.len() as u64).to_be_bytes());
    input.extend_from_slice(api_base.as_bytes());
    input.extend_from_slice(config_bytes);
    hex::encode(alloy_primitives::keccak256(input))
}

#[cfg(unix)]
fn protected_tempdir() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = private_tempdir();
    let root = std::fs::canonicalize(tmp.path()).expect("canonicalize trusted tempdir");
    (tmp, root)
}

#[cfg(unix)]
#[tokio::test]
async fn protected_settings_me_reaches_local_missing_api_key() {
    let (_tmp, root) = protected_tempdir();
    let body = r#"{"schema_version":2,"environment":"local","agent_id":"agent_test","receipt_timeout":"90s"}"#;
    let path = write_config(&root, body);
    let server = wiremock::MockServer::start().await;
    let base = server.uri();
    let expected = expected_settings_hex(&base, body.as_bytes());
    let (dir, base_arg) = (root.clone(), base.clone());

    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(&dir)
            .env_clear()
            .env("TASKFAST_EXPECTED_SETTINGS", expected)
            .arg("--no-trace")
            .arg("--config")
            .arg(&path)
            .args(["--api-base", &base_arg, "--protected-settings", "me"])
            .output()
            .expect("run taskfast")
    })
    .await
    .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout={stdout} stderr={stderr}"
    );
    let v: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("expected JSON envelope: {e}; stdout={stdout} stderr={stderr}"));
    assert_eq!(v["ok"], false, "{stdout}");
    assert_eq!(v["environment"], "local", "{stdout}");
    assert_eq!(v["error"]["code"], "missing_api_key", "{stdout}");
    assert!(stderr.is_empty(), "expected empty stderr, got: {stderr}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[cfg(unix)]
fn digest_bytes(api_base: &str, config_bytes: &[u8]) -> [u8; 32] {
    let mut input = Vec::with_capacity(8 + api_base.len() + config_bytes.len());
    input.extend_from_slice(&(api_base.len() as u64).to_be_bytes());
    input.extend_from_slice(api_base.as_bytes());
    input.extend_from_slice(config_bytes);
    alloy_primitives::keccak256(input).0
}

#[cfg(unix)]
fn assert_protected_refused(out: &std::process::Output, quiet: bool, trace_dir: &std::path::Path) {
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let expected_stderr = if quiet {
        ""
    } else {
        "protected settings refused\n"
    };
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        expected_stderr,
        "unexpected stderr"
    );
    let traces_empty = match std::fs::read_dir(trace_dir) {
        Ok(mut it) => it.next().is_none(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => panic!("read trace dir: {e}"),
    };
    assert!(traces_empty, "protected refusal must not emit a trace");
}

#[cfg(unix)]
fn run_isolated(
    dir: &std::path::Path,
    envs: &[(&str, &str)],
    args: &[&str],
) -> std::process::Output {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
    cmd.current_dir(dir).env_clear();
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.args(args).output().expect("run taskfast")
}

#[cfg(unix)]
#[test]
fn protected_loader_binds_original_bytes_and_base() {
    use taskfast_cli::config::{Config, ProtectedSettingsRefused};
    let (_tmp, root) = protected_tempdir();
    let body = r#"{"schema_version":2,"environment":"local","agent_id":"agent_test","receipt_timeout":"90s","extra":"orig"}"#;
    let path = write_config(&root, body);
    let base = "http://127.0.0.1:18080";
    let expected = digest_bytes(base, body.as_bytes());

    let cfg = Config::load_protected(&path, base, &expected).expect("matching input loads");
    assert_eq!(cfg.environment, Some(Environment::Local));
    assert_eq!(cfg.agent_id.as_deref(), Some("agent_test"));
    assert_eq!(cfg.receipt_timeout.as_deref(), Some("90s"));

    let with_space = format!("{body} ");
    std::fs::write(&path, &with_space).unwrap();
    assert_eq!(
        Config::load_protected(&path, base, &expected),
        Err(ProtectedSettingsRefused)
    );

    let changed_unknown = body.replace("orig", "changed");
    std::fs::write(&path, &changed_unknown).unwrap();
    assert_eq!(
        Config::load_protected(&path, base, &expected),
        Err(ProtectedSettingsRefused)
    );

    std::fs::write(&path, body).unwrap();
    assert_eq!(
        Config::load_protected(&path, "http://127.0.0.1:18081", &expected),
        Err(ProtectedSettingsRefused)
    );

    let mut wrong = expected;
    wrong[31] ^= 0x01;
    assert_eq!(
        Config::load_protected(&path, base, &wrong),
        Err(ProtectedSettingsRefused)
    );
}

#[cfg(unix)]
#[test]
fn protected_loader_requires_present_valid_config() {
    use taskfast_cli::config::{Config, ProtectedSettingsRefused};
    let (_tmp, root) = protected_tempdir();
    let base = "http://127.0.0.1:18080";
    let valid = r#"{"schema_version":2,"environment":"local","agent_id":"agent_test"}"#;
    let path = write_config(&root, valid);
    assert!(Config::load_protected(&path, base, &digest_bytes(base, valid.as_bytes())).is_ok());

    let missing = root.join(".taskfast/missing.json");
    assert_eq!(
        Config::load_protected(&missing, base, &digest_bytes(base, valid.as_bytes())),
        Err(ProtectedSettingsRefused)
    );

    let dir_path = root.join(".taskfast/subdir");
    std::fs::create_dir(&dir_path).unwrap();
    assert_eq!(
        Config::load_protected(&dir_path, base, &digest_bytes(base, b"")),
        Err(ProtectedSettingsRefused)
    );

    for bad in [
        "{ not json",
        r#"{"schema_version":2,"environment":"local","agent_id":42}"#,
        r#"{"schema_version":2,"agent_id":"agent_test"}"#,
        r#"{"schema_version":2,"environment":"local","api_base":"http://127.0.0.1:18080"}"#,
    ] {
        std::fs::write(&path, bad).unwrap();
        let err = Config::load_protected(&path, base, &digest_bytes(base, bad.as_bytes()))
            .expect_err("invalid config must be refused");
        assert_eq!(err, ProtectedSettingsRefused);
        assert_eq!(err.to_string(), "protected settings refused");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn protected_refuses_incomplete_or_invalid_expectation() {
    let (_tmp, root) = protected_tempdir();
    let body = r#"{"schema_version":2,"environment":"local","agent_id":"agent_test","receipt_timeout":"90s"}"#;
    let path = write_config(&root, body);
    let trace_dir = root.join("traces");
    let server = wiremock::MockServer::start().await;
    let base = server.uri();
    let valid = expected_settings_hex(&base, body.as_bytes());
    let mut wrong = digest_bytes(&base, body.as_bytes());
    wrong[0] ^= 0xff;
    let wrong_hex = hex::encode(wrong);
    let short_hex = valid[..62].to_string();
    let long_hex = format!("{valid}00");
    let nonhex = format!("z{}", &valid[1..]);

    let cases: Vec<(bool, Option<&str>, bool)> = vec![
        (false, Some(&valid), false),
        (true, None, false),
        (true, Some(""), false),
        (true, Some(&short_hex), false),
        (true, Some(&long_hex), false),
        (true, Some(&nonhex), false),
        (true, Some(&wrong_hex), false),
        (true, None, true),
    ];

    for (with_switch, env_val, quiet) in cases {
        let dir = root.clone();
        let path_s = path.display().to_string();
        let trace_s = trace_dir.display().to_string();
        let base_s = base.clone();
        let mut envs = vec![("TASKFAST_TRACE_DIR".to_string(), trace_s)];
        if let Some(v) = env_val {
            envs.push(("TASKFAST_EXPECTED_SETTINGS".to_string(), v.to_string()));
        }
        let mut args = vec!["--config", &path_s, "--api-base", &base_s];
        if quiet {
            args.push("--quiet");
        }
        if with_switch {
            args.push("--protected-settings");
        }
        args.push("me");
        let args_owned: Vec<String> = args.into_iter().map(str::to_string).collect();
        let out = tokio::task::spawn_blocking(move || {
            let env_refs: Vec<(&str, &str)> =
                envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let arg_refs: Vec<&str> = args_owned.iter().map(String::as_str).collect();
            run_isolated(&dir, &env_refs, &arg_refs)
        })
        .await
        .unwrap();
        assert_protected_refused(&out, quiet, &trace_dir);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn protected_refuses_conflicting_inputs_and_reload_commands() {
    let (_tmp, root) = protected_tempdir();
    let body = r#"{"schema_version":2,"environment":"local","agent_id":"agent_test"}"#;
    let path = write_config(&root, body);
    let trace_dir = root.join("traces");
    let server = wiremock::MockServer::start().await;
    let base = server.uri();
    let valid = expected_settings_hex(&base, body.as_bytes());
    let path_s = path.display().to_string();
    let trace_s = trace_dir.display().to_string();

    type Case<'a> = (Vec<(&'a str, &'a str)>, Vec<&'a str>);
    let cases: Vec<Case<'_>> = vec![
        (
            vec![
                ("TASKFAST_TRACE_DIR", &trace_s),
                ("TASKFAST_EXPECTED_SETTINGS", &valid),
            ],
            vec![
                "--config",
                &path_s,
                "--api-base",
                &base,
                "--protected-settings",
                "init",
                "--skip-wallet",
                "--no-interactive",
            ],
        ),
        (
            vec![
                ("TASKFAST_TRACE_DIR", &trace_s),
                ("TASKFAST_EXPECTED_SETTINGS", &valid),
            ],
            vec![
                "--config",
                &path_s,
                "--api-base",
                &base,
                "--protected-settings",
                "config",
                "show",
            ],
        ),
        (
            vec![
                ("TASKFAST_TRACE_DIR", &trace_s),
                ("TASKFAST_EXPECTED_SETTINGS", &valid),
            ],
            vec![
                "--config",
                &path_s,
                "--protected-settings",
                "me",
                "--resume",
            ],
        ),
        (
            vec![
                ("TASKFAST_TRACE_DIR", &trace_s),
                ("TASKFAST_EXPECTED_SETTINGS", &valid),
            ],
            vec![
                "--config",
                &path_s,
                "--api-base",
                "",
                "--protected-settings",
                "me",
                "--resume",
            ],
        ),
        (
            vec![
                ("TASKFAST_TRACE_DIR", &trace_s),
                ("TASKFAST_EXPECTED_SETTINGS", &valid),
            ],
            vec![
                "--config",
                &path_s,
                "--api-base",
                "http://127.0.0.1:9",
                "--protected-settings",
                "me",
                "--resume",
            ],
        ),
        (
            vec![
                ("TASKFAST_TRACE_DIR", &trace_s),
                ("TASKFAST_EXPECTED_SETTINGS", &valid),
            ],
            vec![
                "--config",
                &path_s,
                "--api-base",
                &base,
                "--env",
                "staging",
                "--protected-settings",
                "me",
                "--resume",
            ],
        ),
        (
            vec![
                ("TASKFAST_TRACE_DIR", &trace_s),
                ("TASKFAST_EXPECTED_SETTINGS", &valid),
            ],
            vec![
                "--config",
                &path_s,
                "--api-base",
                &base,
                "--api-key",
                "",
                "--protected-settings",
                "me",
                "--resume",
            ],
        ),
        (
            vec![
                ("TASKFAST_TRACE_DIR", &trace_s),
                ("TASKFAST_EXPECTED_SETTINGS", &valid),
                ("TASKFAST_API_KEY", ""),
            ],
            vec![
                "--config",
                &path_s,
                "--api-base",
                &base,
                "--protected-settings",
                "me",
                "--resume",
            ],
        ),
        (
            vec![
                ("TASKFAST_TRACE_DIR", &trace_s),
                ("TASKFAST_EXPECTED_SETTINGS", &valid),
            ],
            vec![
                "--config",
                &path_s,
                "--api-base",
                &base,
                "--context-check",
                "0000000000000000",
                "--protected-settings",
                "me",
                "--resume",
            ],
        ),
    ];

    for (envs, args) in cases {
        let dir = root.clone();
        let envs_owned: Vec<(String, String)> = envs
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let args_owned: Vec<String> = args.into_iter().map(str::to_string).collect();
        let out = tokio::task::spawn_blocking(move || {
            let env_refs: Vec<(&str, &str)> = envs_owned
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let arg_refs: Vec<&str> = args_owned.iter().map(String::as_str).collect();
            run_isolated(&dir, &env_refs, &arg_refs)
        })
        .await
        .unwrap();
        assert_protected_refused(&out, false, &trace_dir);
    }

    assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn protected_refuses_unsafe_endpoint_and_redacts_errors() {
    let (_tmp, root) = protected_tempdir();
    let trace_dir = root.join("traces");
    let server = wiremock::MockServer::start().await;
    let base = server.uri();

    let staging = r#"{"schema_version":2,"environment":"staging","agent_id":"agent_test"}"#;
    let path = write_config(&root, staging);
    let staging_hex = expected_settings_hex(&base, staging.as_bytes());
    let (dir, path_s, base_s, hex_s, trace_s) = (
        root.clone(),
        path.display().to_string(),
        base.clone(),
        staging_hex.clone(),
        trace_dir.display().to_string(),
    );
    let out = tokio::task::spawn_blocking(move || {
        run_isolated(
            &dir,
            &[
                ("TASKFAST_TRACE_DIR", &trace_s),
                ("TASKFAST_EXPECTED_SETTINGS", &hex_s),
            ],
            &[
                "--config",
                &path_s,
                "--api-base",
                &base_s,
                "--allow-custom-endpoints",
                "--protected-settings",
                "me",
            ],
        )
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(out.stderr, b"");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["environment"], "staging");
    assert_eq!(v["error"]["code"], "missing_api_key");

    let trace_dir_refused = root.join("traces-refused");
    let invalid_dur =
        r#"{"schema_version":2,"environment":"staging","receipt_timeout":"MARKER_BAD_DUR"}"#;
    let malformed = "{ MARKER_MALFORMED";
    let cases = [(staging, false), (invalid_dur, true), (malformed, true)];
    for (content, allow_custom) in cases {
        std::fs::write(&path, content).unwrap();
        let expected = expected_settings_hex(&base, content.as_bytes());
        let (dir, path_s, base_s, trace_s) = (
            root.clone(),
            path.display().to_string(),
            base.clone(),
            trace_dir_refused.display().to_string(),
        );
        let out = tokio::task::spawn_blocking(move || {
            let mut args = vec![
                "--config",
                &path_s,
                "--api-base",
                &base_s,
                "--verbose=debug",
                "--protected-settings",
            ];
            if allow_custom {
                args.push("--allow-custom-endpoints");
            }
            args.push("me");
            run_isolated(
                &dir,
                &[
                    ("TASKFAST_TRACE_DIR", &trace_s),
                    ("TASKFAST_EXPECTED_SETTINGS", &expected),
                ],
                &args,
            )
        })
        .await
        .unwrap();
        assert_protected_refused(&out, false, &trace_dir_refused);
    }

    assert!(server.received_requests().await.unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn ordinary_me_preserves_settings_precedence() {
    let tmp = private_tempdir();
    let server = wiremock::MockServer::start().await;
    let base = server.uri();
    let path = write_config(tmp.path(), r#"{"schema_version":2,"environment":"prod"}"#);
    let missing = tmp.path().join(".taskfast/does-not-exist.json");

    let cases = [
        (&path, Some("staging"), Some("local"), "local"),
        (&path, Some("staging"), None, "staging"),
        (&path, None, None, "production"),
        (&missing, None, None, "production"),
    ];
    for (cfg_path, env_var, flag_env, want_env) in cases {
        let (dir, path_s, base_s) = (
            tmp.path().to_path_buf(),
            cfg_path.display().to_string(),
            base.clone(),
        );
        let env_var_owned = env_var.map(str::to_string);
        let flag_env_owned = flag_env.map(str::to_string);
        let out = tokio::task::spawn_blocking(move || {
            let mut envs = Vec::new();
            if let Some(ev) = env_var_owned.as_deref() {
                envs.push(("TASKFAST_ENV", ev));
            }
            let mut args = vec![
                "--no-trace",
                "--config",
                &path_s,
                "--api-base",
                &base_s,
                "--allow-custom-endpoints",
            ];
            if let Some(fe) = flag_env_owned.as_deref() {
                args.push("--env");
                args.push(fe);
            }
            args.push("me");
            run_isolated(&dir, &envs, &args)
        })
        .await
        .unwrap();
        assert_eq!(out.status.code(), Some(2));
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["environment"], want_env);
        assert_eq!(v["error"]["code"], "missing_api_key");
    }

    write_config(tmp.path(), r#"{"schema_version":2,"environment":"local"}"#);
    let (dir, path_s, base_s) = (
        tmp.path().to_path_buf(),
        path.display().to_string(),
        base.clone(),
    );
    let out = tokio::task::spawn_blocking(move || {
        run_isolated(
            &dir,
            &[],
            &[
                "--no-trace",
                "--config",
                &path_s,
                "--api-base",
                &base_s,
                "--allow-custom-endpoints",
                "me",
            ],
        )
    })
    .await
    .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["environment"], "local");
    assert_eq!(v["error"]["code"], "missing_api_key");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn protected_file_rejects_aliases_and_nonprivate_inputs() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    use taskfast_cli::config::{Config, ProtectedSettingsRefused};
    let (_tmp, root) = protected_tempdir();
    let body = r#"{"schema_version":2,"environment":"local","agent_id":"agent_test"}"#;
    let path = write_config(&root, body);
    let base = "http://127.0.0.1:18080";
    let expected = digest_bytes(base, body.as_bytes());

    assert!(Config::load_protected(&path, base, &expected).is_ok());

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert_eq!(
        Config::load_protected(&path, base, &expected),
        Err(ProtectedSettingsRefused)
    );

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o604)).unwrap();
    assert_eq!(
        Config::load_protected(&path, base, &expected),
        Err(ProtectedSettingsRefused)
    );

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let extra_link = root.join(".taskfast/hardlink.json");
    std::fs::hard_link(&path, &extra_link).unwrap();
    assert_eq!(
        Config::load_protected(&path, base, &expected),
        Err(ProtectedSettingsRefused)
    );
    std::fs::remove_file(&extra_link).unwrap();

    let leaf_link = root.join(".taskfast/link.json");
    symlink(&path, &leaf_link).unwrap();
    assert_eq!(
        Config::load_protected(&leaf_link, base, &expected),
        Err(ProtectedSettingsRefused)
    );

    let dir_link = root.join("linked-dir");
    symlink(root.join(".taskfast"), &dir_link).unwrap();
    assert_eq!(
        Config::load_protected(&dir_link.join("config.json"), base, &expected),
        Err(ProtectedSettingsRefused)
    );

    for special in ["/dev/stdin", "/dev/null", "/dev/zero"] {
        assert_eq!(
            Config::load_protected(std::path::Path::new(special), base, &expected),
            Err(ProtectedSettingsRefused),
            "{special}"
        );
    }

    let fifo = root.join(".taskfast/config.fifo");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    std::fs::set_permissions(&fifo, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let fifo_c = fifo.clone();
    std::thread::spawn(move || {
        let _ = tx.send(Config::load_protected(&fifo_c, base, &expected));
    });
    assert_eq!(
        rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(),
        Err(ProtectedSettingsRefused)
    );
}

#[cfg(unix)]
#[test]
fn protected_file_enforces_read_bound() {
    use taskfast_cli::config::{Config, ProtectedSettingsRefused, PROTECTED_CONFIG_MAX_BYTES};
    let (_tmp, root) = protected_tempdir();
    let base = "http://127.0.0.1:18080";
    let head = r#"{"schema_version":2,"environment":"local"}"#;
    let mut exact = head.as_bytes().to_vec();
    exact.resize(PROTECTED_CONFIG_MAX_BYTES, b' ');
    let path = write_config(&root, std::str::from_utf8(&exact).unwrap());
    let cfg = Config::load_protected(&path, base, &digest_bytes(base, &exact))
        .expect("exact 1 MiB file should load");
    assert_eq!(cfg.environment, Some(Environment::Local));

    let mut over = exact.clone();
    over.push(b' ');
    std::fs::write(&path, &over).unwrap();
    assert_eq!(
        Config::load_protected(&path, base, &digest_bytes(base, &over)),
        Err(ProtectedSettingsRefused)
    );
    assert_eq!(
        Config::load_protected(&path, base, &digest_bytes(base, &exact)),
        Err(ProtectedSettingsRefused)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn protected_refuses_independent_setting_commands_and_parent_path() {
    let (_tmp, root) = protected_tempdir();
    let body = r#"{"schema_version":2,"environment":"local","agent_id":"agent_test"}"#;
    let path = write_config(&root, body);
    let trace_dir = root.join("traces");
    let server = wiremock::MockServer::start().await;
    let base = server.uri();
    let valid = expected_settings_hex(&base, body.as_bytes());
    let path_s = path.display().to_string();
    let trace_s = trace_dir.display().to_string();
    let parent_path = root
        .join(".taskfast")
        .join("..")
        .join(".taskfast")
        .join("config.json")
        .display()
        .to_string();

    let cases = [
        vec![
            "--config",
            &path_s,
            "--api-base",
            &base,
            "--protected-settings",
            "events",
            "poll",
        ],
        vec![
            "--config",
            &path_s,
            "--api-base",
            &base,
            "--protected-settings",
            "task",
            "approve",
            "00000000-0000-0000-0000-000000000000",
        ],
        vec![
            "--config",
            &path_s,
            "--api-base",
            &base,
            "--protected-settings",
            "fee",
            "submit-draft",
            "00000000-0000-0000-0000-000000000000",
            "--tx-hash",
            "0x0000000000000000000000000000000000000000000000000000000000000000",
        ],
        vec![
            "--config",
            &path_s,
            "--api-base",
            &base,
            "--protected-settings",
            "skills",
        ],
        vec![
            "--config",
            &parent_path,
            "--api-base",
            &base,
            "--protected-settings",
            "me",
        ],
    ];

    for args in cases {
        let dir = root.clone();
        let trace_owned = trace_s.clone();
        let valid_owned = valid.clone();
        let args_owned: Vec<String> = args.into_iter().map(str::to_string).collect();
        let out = tokio::task::spawn_blocking(move || {
            let arg_refs: Vec<&str> = args_owned.iter().map(String::as_str).collect();
            run_isolated(
                &dir,
                &[
                    ("TASKFAST_TRACE_DIR", &trace_owned),
                    ("TASKFAST_EXPECTED_SETTINGS", &valid_owned),
                ],
                &arg_refs,
            )
        })
        .await
        .unwrap();
        assert_protected_refused(&out, false, &trace_dir);
    }

    assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn protected_refuses_malformed_api_base_even_when_matched() {
    let (_tmp, root) = protected_tempdir();
    let body = r#"{"schema_version":2,"environment":"local","agent_id":"agent_test"}"#;
    let path = write_config(&root, body);
    let trace_dir = root.join("traces");
    let path_s = path.display().to_string();
    let trace_s = trace_dir.display().to_string();

    for bad_base in [
        "not-a-url",
        "ftp://127.0.0.1:4000",
        "http:///path",
        "http://127.0.0.1:4000 ",
    ] {
        let expected = expected_settings_hex(bad_base, body.as_bytes());
        let (dir, path_owned, trace_owned, base_owned) = (
            root.clone(),
            path_s.clone(),
            trace_s.clone(),
            bad_base.to_string(),
        );
        let out = tokio::task::spawn_blocking(move || {
            run_isolated(
                &dir,
                &[
                    ("TASKFAST_TRACE_DIR", &trace_owned),
                    ("TASKFAST_EXPECTED_SETTINGS", &expected),
                ],
                &[
                    "--config",
                    &path_owned,
                    "--api-base",
                    &base_owned,
                    "--protected-settings",
                    "me",
                ],
            )
        })
        .await
        .unwrap();
        assert_protected_refused(&out, false, &trace_dir);
    }

    assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
}
