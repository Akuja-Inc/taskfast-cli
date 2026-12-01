// SPDX-License-Identifier: MIT
//! The prompted Generate choice with no `--keystore-path` writes to the
//! default wallet directory. This binary holds one test because it sets
//! process-wide environment variables.
#![cfg(unix)]

use std::io;
use std::os::unix::fs::PermissionsExt;

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroize::Zeroizing;

use taskfast_agent::keystore;
use taskfast_cli::cmd::init::{run_with_prompter, Args};
use taskfast_cli::cmd::init_tui::{Prompter, WalletMode};
use taskfast_cli::cmd::Ctx;
use taskfast_cli::config::Config;
use taskfast_cli::Environment;

mod common;
use common::private_tempdir;

const AGENT_ID: &str = "11111111-2222-3333-4444-555555555555";

struct GeneratePrompter;

impl Prompter for GeneratePrompter {
    fn pat(&self, _: &str) -> io::Result<Zeroizing<String>> {
        Ok(Zeroizing::new("tf_user_gen".into()))
    }
    fn wallet_mode(&self) -> io::Result<WalletMode> {
        Ok(WalletMode::Generate)
    }
    fn wallet_address(&self) -> io::Result<String> {
        Err(io::Error::other("unexpected wallet_address prompt"))
    }
    fn wallet_password(&self) -> io::Result<Zeroizing<String>> {
        Ok(Zeroizing::new("s3kret-prompt".into()))
    }
}

fn args() -> Args {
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

async fn mount(server: &MockServer, verb: &str, route: &str, status: u16, body: serde_json::Value) {
    Mock::given(method(verb))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

#[tokio::test]
async fn interactive_generate_without_a_keystore_path_encrypts_with_the_prompted_password() {
    let server = MockServer::start().await;
    mount(
        &server,
        "GET",
        "/users/me",
        200,
        json!({"name": "Gen", "email": "gen@example.com"}),
    )
    .await;
    mount(
        &server,
        "POST",
        "/agents",
        201,
        json!({"id": AGENT_ID, "api_key": "am_live_minted_default", "name": "taskfast-agent", "status": "active"}),
    )
    .await;
    mount(
        &server,
        "GET",
        "/agents/me",
        200,
        json!({"id": AGENT_ID, "name": "taskfast-agent", "status": "active", "capabilities": ["general"]}),
    )
    .await;
    mount(
        &server,
        "GET",
        "/agents/me/readiness",
        200,
        json!({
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
        }),
    )
    .await;
    mount(
        &server,
        "POST",
        "/agents/me/wallet",
        200,
        json!({
            "tempo_wallet_address": "0x0000000000000000000000000000000000000000",
            "payout_method": "tempo_wallet",
            "payment_method": "tempo",
        }),
    )
    .await;

    let tmp = private_tempdir();
    let data = tmp.path().join("data");
    std::env::set_var("XDG_DATA_HOME", &data);
    std::env::set_var("TASKFAST_WALLET_PASSWORD", "env-pw-must-lose");
    let cfg_path = tmp.path().join(".taskfast").join("config.json");
    let ctx = Ctx {
        api_key: None,
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: cfg_path.clone(),
        dry_run: false,
        quiet: true,
        ..Default::default()
    };

    run_with_prompter(&ctx, args(), &GeneratePrompter, true)
        .await
        .expect("generate path should succeed");

    let wallets = data.join("taskfast").join("wallets");
    let files: Vec<_> = std::fs::read_dir(&wallets)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let file = &files[0];
    let mode = std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    keystore::load_signer(file, "s3kret-prompt").expect("the prompted password opens it");
    assert!(keystore::load_signer(file, "env-pw-must-lose").is_err());
    let loaded = Config::load(&cfg_path).unwrap();
    assert_eq!(loaded.keystore_path.as_deref(), Some(file.as_path()));
}
