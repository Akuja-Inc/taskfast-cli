// SPDX-License-Identifier: MIT
//! `Bootstrap::identity` against a wiremock server.

use std::io;
use std::path::PathBuf;

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroize::Zeroizing;

use taskfast_cli::bootstrap::{
    AgentOutcome, Bootstrap, Identity, KeyIntent, Plan, Session, WalletGate,
};
use taskfast_cli::cmd::init_tui::{Prompter, WalletMode};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::{Config, Environment, ExitCode};

mod common;
use common::private_tempdir;

const MINTED_KEY: &str = "am_live_minted_0123456789abcdef";
const NEW_KEY: &str = "am_live_unclaimed_0123456789abcdef";
const CLAIM_URL: &str = "https://staging.taskfast.app/new/claim?claim_token=tok";

struct TypedPat(&'static str);

impl Prompter for TypedPat {
    fn pat(&self, _: &str) -> io::Result<Zeroizing<String>> {
        Ok(Zeroizing::new(self.0.to_string()))
    }
    fn wallet_mode(&self) -> io::Result<WalletMode> {
        Err(io::Error::other("unexpected prompt"))
    }
    fn wallet_address(&self) -> io::Result<String> {
        Err(io::Error::other("unexpected prompt"))
    }
    fn wallet_password(&self) -> io::Result<Zeroizing<String>> {
        Err(io::Error::other("unexpected prompt"))
    }
}

struct Gate {
    refuse: bool,
}

impl WalletGate for Gate {
    fn prompt(&mut self) -> Result<(), CmdError> {
        Ok(())
    }
    fn preflight(&self) -> Result<(), CmdError> {
        if self.refuse {
            Err(CmdError::Usage("wallet signal missing".into()))
        } else {
            Ok(())
        }
    }
}

fn ctx_for(server: &MockServer, config_path: PathBuf, dry_run: bool) -> Ctx {
    Ctx {
        api_key: None,
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path,
        dry_run,
        quiet: true,
        ..Default::default()
    }
}

fn plan(human_api_key: Option<&str>) -> Plan {
    Plan {
        key: KeyIntent {
            human_api_key: human_api_key.map(String::from),
            name: "taskfast-agent".into(),
            description: "Headless agent registered via taskfast init".into(),
            capabilities: Vec::new(),
        },
    }
}

fn config_path_in(dir: &std::path::Path) -> PathBuf {
    dir.join(".taskfast").join("config.json")
}

async fn identity(
    ctx: &Ctx,
    prompter: &TypedPat,
    interactive: bool,
    plan: &Plan,
    cfg: &Config,
    refuse: bool,
) -> Result<Identity, CmdError> {
    let mut session = Session::staged(&ctx.config_path)?;
    Bootstrap {
        ctx,
        prompter,
        interactive,
        prompt_blocked: false,
    }
    .identity(plan, cfg, &mut session, &mut Gate { refuse })
    .await
}

async fn mount_post_agents(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/agents"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": "11111111-1111-1111-1111-111111111111",
            "api_key": MINTED_KEY,
            "name": "taskfast-agent",
            "status": "active",
        })))
        .expect(1)
        .mount(server)
        .await;
}

async fn mount_post_new(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/new"))
        .respond_with(response)
        .expect(1)
        .mount(server)
        .await;
}

fn created() -> ResponseTemplate {
    ResponseTemplate::new(201).set_body_json(json!({
        "agent_id": "22222222-2222-2222-2222-222222222222",
        "api_key": NEW_KEY,
        "claim_url": CLAIM_URL,
        "expires_at": "2026-11-26T17:48:51Z",
        "terms_accepted": true,
    }))
}

fn ready(identity: Identity) -> (String, AgentOutcome) {
    match identity {
        Identity::Ready { api_key, outcome } => (api_key, outcome),
        Identity::Preview(v) => panic!("expected a live identity, got preview {v}"),
    }
}

fn preview(identity: Identity) -> serde_json::Value {
    match identity {
        Identity::Preview(v) => v,
        Identity::Ready { .. } => panic!("expected a preview"),
    }
}

#[tokio::test]
async fn identity_pat_mint_continues_with_the_minted_key() {
    let server = MockServer::start().await;
    mount_post_agents(&server).await;
    let tmp = private_tempdir();
    let ctx = ctx_for(&server, config_path_in(tmp.path()), false);

    let got = identity(
        &ctx,
        &TypedPat(""),
        false,
        &plan(Some("tf_user_x")),
        &Config::default(),
        false,
    )
    .await
    .expect("mint");
    let (api_key, outcome) = ready(got);
    assert_eq!(api_key, MINTED_KEY);
    assert!(matches!(outcome, AgentOutcome::Minted(_)));
}

#[tokio::test]
async fn identity_empty_prompted_pat_is_a_usage_error_before_any_request() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let ctx = ctx_for(&server, config_path_in(tmp.path()), false);

    let err = identity(
        &ctx,
        &TypedPat(""),
        true,
        &plan(None),
        &Config::default(),
        false,
    )
    .await
    .err()
    .expect("empty PAT");
    assert!(
        matches!(&err, CmdError::Usage(m) if m == "PAT is empty"),
        "{err:?}"
    );
    let sent = server.received_requests().await.unwrap();
    assert!(
        sent.iter().all(|r| r.url.path() != "/agents"),
        "no mint request"
    );
}

#[tokio::test]
async fn identity_dry_run_previews_both_mint_kinds_without_a_request() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let ctx = ctx_for(&server, config_path_in(tmp.path()), true);

    let pat = identity(
        &ctx,
        &TypedPat(""),
        false,
        &plan(Some("tf_user_x")),
        &Config::default(),
        false,
    )
    .await
    .expect("preview");
    let pat = preview(pat);
    assert_eq!(pat["agent"]["action"], "would_mint");
    assert_eq!(pat["agent"]["capabilities"], json!(["general"]));
    assert_eq!(pat["ready_to_work"], false);

    let new = identity(
        &ctx,
        &TypedPat(""),
        false,
        &plan(None),
        &Config::default(),
        false,
    )
    .await
    .expect("preview");
    assert_eq!(preview(new)["agent"]["action"], "would_mint_unclaimed");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn identity_post_new_saves_the_key_and_claim_link_for_a_later_failure() {
    let server = MockServer::start().await;
    mount_post_new(&server, created()).await;
    let tmp = private_tempdir();
    let ctx = ctx_for(&server, config_path_in(tmp.path()), false);

    let got = identity(
        &ctx,
        &TypedPat(""),
        false,
        &plan(None),
        &Config::default(),
        false,
    )
    .await
    .expect("POST /new");
    let (api_key, _) = ready(got);
    assert_eq!(api_key, NEW_KEY);

    let pending = tmp.path().join(".taskfast/.taskfast-pending");
    let records: Vec<_> = std::fs::read_dir(&pending)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("key-"))
        .collect();
    assert_eq!(records.len(), 1);
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&records[0]).unwrap()).unwrap();
    assert_eq!(record["api_key"], NEW_KEY);
    assert_eq!(record["claim_url"], CLAIM_URL);
}

#[tokio::test]
async fn identity_post_new_refusals_keep_their_error_and_write_nothing() {
    for (status, body) in [
        (404, json!({"error": "not_found", "message": "gone"})),
        (
            429,
            json!({"error": "rate_limited", "message": "slow down", "retry_after_seconds": 86400}),
        ),
        (
            503,
            json!({"error": "try_later", "message": "Terms are not published yet", "retry_after_seconds": 3600}),
        ),
    ] {
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(status).set_body_json(body);
        if status == 429 {
            response = response.insert_header("Retry-After", "86400");
        }
        mount_post_new(&server, response).await;
        let tmp = private_tempdir();
        let cfg_path = config_path_in(tmp.path());
        let ctx = ctx_for(&server, cfg_path.clone(), false);

        let err = identity(
            &ctx,
            &TypedPat(""),
            false,
            &plan(None),
            &Config::default(),
            false,
        )
        .await
        .err()
        .expect("refused");
        match (status, &err) {
            (404, CmdError::MissingApiKey) => {
                assert_eq!(err.exit_code(), CmdError::MissingApiKey.exit_code())
            }
            (429, CmdError::RateLimited { retry_after }) => {
                assert_eq!(retry_after.as_secs(), 86_400)
            }
            (503, CmdError::Server(m)) => assert!(m.contains("Terms are not published"), "{m}"),
            _ => panic!("{status}: {err:?}"),
        }
        let _: ExitCode = err.exit_code();
        assert!(!cfg_path.exists());
        let saved = std::fs::read_dir(tmp.path().join(".taskfast/.taskfast-pending"))
            .into_iter()
            .flatten()
            .any(|e| e.unwrap().file_name().to_string_lossy().starts_with("key-"));
        assert!(!saved, "no key record on a refusal");
    }
}

#[tokio::test]
async fn identity_blank_or_too_long_name_stops_before_the_request() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let ctx = ctx_for(&server, config_path_in(tmp.path()), false);

    for name in ["   ".to_string(), "n".repeat(500)] {
        let mut p = plan(None);
        p.key.name = name;
        let err = identity(&ctx, &TypedPat(""), false, &p, &Config::default(), false)
            .await
            .err()
            .expect("bad name");
        assert!(
            matches!(&err, CmdError::Usage(m) if m.starts_with("--agent-name")),
            "{err:?}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn identity_missing_wallet_signal_stops_before_the_request() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let ctx = ctx_for(&server, config_path_in(tmp.path()), false);

    let err = identity(
        &ctx,
        &TypedPat(""),
        false,
        &plan(None),
        &Config::default(),
        true,
    )
    .await
    .err()
    .expect("preflight");
    assert!(
        matches!(&err, CmdError::Usage(m) if m == "wallet signal missing"),
        "{err:?}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn identity_config_key_beats_human_api_key() {
    let server = MockServer::start().await;
    let tmp = private_tempdir();
    let ctx = ctx_for(&server, config_path_in(tmp.path()), false);
    let cfg = Config {
        api_key: Some("am_live_from_config".into()),
        ..Config::default()
    };

    let got = identity(
        &ctx,
        &TypedPat(""),
        false,
        &plan(Some("tf_user_x")),
        &cfg,
        false,
    )
    .await
    .expect("pre-existing key");
    let (api_key, outcome) = ready(got);
    assert_eq!(api_key, "am_live_from_config");
    assert!(matches!(outcome, AgentOutcome::PreExisting));
    assert!(server.received_requests().await.unwrap().is_empty());
}
