// SPDX-License-Identifier: MIT
//! CLI and Rust API regression tests for the removal of `taskfast settle` (#1047).

use std::process::{Command, Output};

use taskfast_cli::cmd::settle::{run, Args};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::Environment;
use wiremock::MockServer;

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";

fn ctx_for(server: &MockServer, key: Option<&str>) -> Ctx {
    Ctx {
        api_key: key.map(String::from),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: std::path::PathBuf::from("/dev/null"),
        dry_run: false,
        quiet: true,
        ..Default::default()
    }
}

async fn cli(api: &MockServer, args: &[&str]) -> Output {
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfast"));
    command
        .current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
        .args(["--api-base", &api.uri(), "--api-key", "k"])
        .args(args);
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn settle_is_an_unknown_subcommand() {
    let api = MockServer::start().await;

    for args in [["settle", "--help"], ["settle", TASK_ID]] {
        let out = cli(&api, &args).await;
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(
            stderr.contains("unrecognized subcommand 'settle'"),
            "{stderr}"
        );
        assert!(out.stdout.is_empty(), "{args:?}: {:?}", out.stdout);
    }
    for args in [
        &["--help"][..],
        &["task", "approve", "--help"],
        &["escrow", "sign", "--help"],
        &["escrow", "payout-approval", "--help"],
    ] {
        let out = cli(&api, args).await;
        assert_eq!(out.status.code(), Some(0), "{args:?}: {out:?}");
        let help = String::from_utf8(out.stdout).unwrap();
        assert!(
            !help
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == "settle"),
            "{args:?}: {help}"
        );
    }
    let requests = api.received_requests().await.unwrap();
    assert!(requests.is_empty(), "unexpected requests: {requests:?}");
}

#[tokio::test]
async fn legacy_settle_returns_usage_without_http() {
    let api = MockServer::start().await;
    let result = run(
        &ctx_for(&api, Some("test-key")),
        Args {
            task_id: TASK_ID.into(),
            deadline_unix: None,
            keystore: None,
            wallet_password_file: None,
            wallet_address: None,
            yes: false,
        },
    )
    .await;

    let requests = api.received_requests().await.unwrap();
    assert!(requests.is_empty(), "unexpected requests: {requests:?}");
    let err = result.unwrap_err();
    assert_eq!(err.exit_code().as_u8(), 2);
    let CmdError::Usage(message) = err else {
        panic!("expected a usage error, got {err:?}");
    };
    assert!(message.contains("taskfast task approve"), "{message}");
    assert!(
        message.contains("taskfast escrow payout-approval"),
        "{message}"
    );
}
