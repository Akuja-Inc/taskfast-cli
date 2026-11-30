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

const V1: &str =
    r#"{"schema_version":1,"api_base":"https://x","network":"testnet","wallet_address":"0xfeed"}"#;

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
