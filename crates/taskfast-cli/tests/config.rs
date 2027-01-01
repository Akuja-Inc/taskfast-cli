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
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        env["error"]["message"],
        format!(
            "usage: config {} has schema_version 3 but this CLI supports up to 2; upgrade taskfast instead of migrating",
            path.display()
        )
    );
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

// Rule for the cases below (gh#512): a save of an existing config keeps every
// field this CLI does not know, with its exact value text.
const UNKNOWN: &str = r#""worker_label":"nightly","future_id":18446744073709551617,"ratio":1.10,"nested":{"big":18446744073709551617,"list":[1.10]}"#;

fn assert_keeps_unknown(text: &str) {
    for token in [
        r#""worker_label": "nightly""#,
        r#""future_id": 18446744073709551617"#,
        r#""ratio": 1.10"#,
        r#""nested": {"big":18446744073709551617,"list":[1.10]}"#,
    ] {
        assert!(text.contains(token), "lost {token}: {text}");
    }
}

#[cfg(unix)]
fn assert_saved(out: &std::process::Output, path: &std::path::Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::read_to_string(path).unwrap()
}

#[cfg(unix)]
#[test]
fn config_set_preserves_unknown_fields() {
    let tmp = private_tempdir();
    let path = write_config(
        tmp.path(),
        &format!(r#"{{"schema_version":2,"wallet_address":"0xabc",{UNKNOWN}}}"#),
    );

    let out = taskfast(tmp.path(), &["config", "set", "wallet_address", "0xfeed"]);
    let text = assert_saved(&out, &path);
    assert!(text.contains(r#""wallet_address": "0xfeed""#), "{text}");
    assert_keeps_unknown(&text);
}

#[cfg(unix)]
#[test]
fn config_set_unset_removes_only_the_named_field() {
    let tmp = private_tempdir();
    // The key is repeated: the loader keeps the last one, and neither may survive.
    let path = write_config(
        tmp.path(),
        &format!(
            r#"{{"api_key":"tk_test_one","api_key":"tk_test_two","wallet_address":"0xfeed",{UNKNOWN}}}"#
        ),
    );

    let out = taskfast(tmp.path(), &["config", "set", "api_key", "--unset"]);
    let text = assert_saved(&out, &path);
    assert!(
        !text.contains("api_key") && !text.contains("tk_test"),
        "{text}"
    );
    assert!(text.contains(r#""schema_version": 2"#), "{text}");
    assert!(text.contains(r#""wallet_address": "0xfeed""#), "{text}");
    assert_keeps_unknown(&text);
}

#[cfg(unix)]
#[test]
fn config_set_unset_removes_a_null_field() {
    let tmp = private_tempdir();
    let path = write_config(
        tmp.path(),
        &format!(r#"{{"schema_version":2,"api_key":null,"claim_url":null,{UNKNOWN}}}"#),
    );

    let out = taskfast(tmp.path(), &["config", "set", "api_key", "--unset"]);
    let text = assert_saved(&out, &path);
    assert!(!text.contains("api_key"), "{text}");
    // A null the command did not name stays.
    assert!(text.contains(r#""claim_url": null"#), "{text}");
    assert_keeps_unknown(&text);
}

#[cfg(unix)]
#[test]
fn config_set_clears_a_null_field_of_every_key_it_can_set() {
    for key in [
        "environment",
        "api_key",
        "wallet_address",
        "keystore_path",
        "agent_id",
        "webhook_url",
        "webhook_secret_path",
    ] {
        for clear in ["--unset", ""] {
            let tmp = private_tempdir();
            let path = write_config(
                tmp.path(),
                &format!(r#"{{"schema_version":2,"{key}":null,{UNKNOWN}}}"#),
            );

            let out = taskfast(tmp.path(), &["config", "set", key, clear]);
            let text = assert_saved(&out, &path);
            assert!(!text.contains(key), "{key} {clear:?}: {text}");
            assert_keeps_unknown(&text);
        }
    }
}

#[cfg(unix)]
#[test]
fn config_set_writes_an_array_config_as_an_object() {
    let tmp = private_tempdir();
    let path = write_config(tmp.path(), "[2]");

    let out = taskfast(tmp.path(), &["config", "set", "wallet_address", "0xfeed"]);
    let on_disk: serde_json::Value = serde_json::from_str(&assert_saved(&out, &path)).unwrap();
    assert_eq!(
        on_disk,
        serde_json::json!({"schema_version": 2, "wallet_address": "0xfeed"})
    );
}

#[cfg(unix)]
#[test]
fn config_migrate_changes_only_the_version_and_removed_keys() {
    let tmp = private_tempdir();
    let path = write_config(
        tmp.path(),
        &format!(
            r#"{{"schema_version":1,"api_base":"https://x","network":"testnet","environment":"production","claim_url":null,"wallet_address":"0xfeed",{UNKNOWN}}}"#
        ),
    );

    let out = taskfast(tmp.path(), &["config", "migrate"]);
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        env["data"]["removed"],
        serde_json::json!(["api_base", "network"])
    );
    assert_eq!(
        assert_saved(&out, &path),
        r#"{
  "claim_url": null,
  "environment": "production",
  "future_id": 18446744073709551617,
  "nested": {"big":18446744073709551617,"list":[1.10]},
  "ratio": 1.10,
  "schema_version": 2,
  "wallet_address": "0xfeed",
  "worker_label": "nightly"
}"#
    );
}

/// Runs `taskfast init --skip-wallet` against a loopback server that answers
/// only the profile, readiness and (when `mints` is 1) `POST /new` routes.
/// Returns the saved config text.
#[cfg(unix)]
async fn init_over(config: &str, extra: &[&str], key: &str, mints: usize) -> String {
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let tmp = private_tempdir();
    let cfg_path = write_config(tmp.path(), config);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/new"))
        .and(header("content-type", "application/json"))
        .and(body_partial_json(serde_json::json!({
            "name": "taskfast-agent",
            "description": "Headless agent registered via taskfast init",
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "agent_id": "11111111-1111-1111-1111-111111111111",
            "api_key": "tk_test_minted",
            "claim_url": "https://staging.taskfast.app/new/claim?claim_token=tk_test_fresh",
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
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .and(header("x-api-key", key))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "11111111-1111-1111-1111-111111111111",
            "name": "alice",
            "status": "active",
            "capabilities": [],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .and(header("x-api-key", key))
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
    let extra: Vec<String> = extra.iter().map(|s| (*s).to_string()).collect();
    let out = tokio::task::spawn_blocking(move || {
        let mut args = vec!["--env", "local", "--allow-custom-endpoints"];
        args.extend(["--api-base", &base]);
        args.extend(extra.iter().map(String::as_str));
        args.extend(["init", "--skip-wallet", "--no-interactive"]);
        taskfast(&dir, &args)
    })
    .await
    .unwrap();
    let text = assert_saved(&out, &cfg_path);

    let mut sent = Vec::new();
    for r in server.received_requests().await.unwrap() {
        let query = r.url.query().map_or(String::new(), |q| format!("?{q}"));
        sent.push(format!("{} {}{query}", r.method, r.url.path()));
        let auth = ["x-api-key", "authorization"].map(|h| r.headers.contains_key(h));
        // `POST /new` takes no credential; the other calls carry the agent key.
        assert_eq!(auth, [r.url.path() != "/new", false], "{sent:?}");
    }
    let mut expected = vec!["POST /new"; mints];
    // Readiness is read before the wallet step and again for the report.
    expected.extend([
        "GET /agents/me",
        "GET /agents/me/readiness",
        "GET /agents/me/readiness",
    ]);
    assert_eq!(sent, expected);
    text
}

#[cfg(unix)]
#[tokio::test]
async fn init_preserves_unknown_fields() {
    let text = init_over(
        &format!(
            r#"{{"schema_version":2,"environment":"local","api_key":"tk_test_old","claim_url":"https://staging.taskfast.app/new/claim?claim_token=tk_test_claim","claim_expires_at":"2026-12-03T00:00:00Z",{UNKNOWN}}}"#
        ),
        &["--api-key", "tk_test_new"],
        "tk_test_new",
        0,
    )
    .await;
    assert!(text.contains(r#""api_key": "tk_test_new""#), "{text}");
    // The other agent's claim link must not come back from the old file.
    assert!(!text.contains("claim_"), "{text}");
    assert_keeps_unknown(&text);
}

#[cfg(unix)]
#[tokio::test]
async fn init_mint_preserves_unknown_fields() {
    let text = init_over(
        &format!(r#"{{"schema_version":2,"agent_id":"old",{UNKNOWN}}}"#),
        &[],
        "tk_test_minted",
        1,
    )
    .await;
    assert!(text.contains(r#""api_key": "tk_test_minted""#), "{text}");
    assert!(!text.contains(r#""old""#), "{text}");
    assert_keeps_unknown(&text);
}

#[cfg(unix)]
#[tokio::test]
async fn init_removes_the_null_claim_fields_of_a_replaced_key() {
    let config = format!(
        r#"{{"schema_version":2,"environment":"local","api_key":"tk_test_old","claim_url":null,"claim_expires_at":null,"webhook_url":null,{UNKNOWN}}}"#
    );

    let text = init_over(&config, &["--api-key", "tk_test_new"], "tk_test_new", 0).await;
    assert!(text.contains(r#""api_key": "tk_test_new""#), "{text}");
    assert!(!text.contains("claim_"), "{text}");
    assert!(text.contains(r#""webhook_url": null"#), "{text}");
    assert_keeps_unknown(&text);

    // The same key: `init` does not change the claim fields, so they stay.
    let text = init_over(&config, &["--api-key", "tk_test_old"], "tk_test_old", 0).await;
    assert!(text.contains(r#""claim_url": null"#), "{text}");
    assert!(text.contains(r#""claim_expires_at": null"#), "{text}");
}
