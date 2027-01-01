// SPDX-License-Identifier: MIT
//! Wiremock tests for the thin-wrapper verbs: payment / dispute / agent /
//! platform / wallet. All are read-heavy; the shared test shape is "mock
//! an endpoint, drive the subcommand, assert envelope shape + one error
//! case."

use serde_json::{json, Value};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::agent::{
    self as agent_cmd, Command as AgentCommand, GetArgs as AgentGetArgs, ListArgs as AgentListArgs,
    UpdateMeArgs,
};
use taskfast_cli::cmd::dispute::{self as dispute_cmd, Args as DisputeArgs};
use taskfast_cli::cmd::payment::{
    self as payment_cmd, Command as PaymentCommand, GetArgs as PaymentGetArgs,
    ListArgs as PaymentListArgs,
};
use taskfast_cli::cmd::platform::{self as platform_cmd, Command as PlatformCommand};
use taskfast_cli::cmd::wallet::{self as wallet_cmd, Command as WalletCommand};
use taskfast_cli::cmd::{CmdError, Ctx};
use taskfast_cli::{Envelope, Environment};

const TASK: &str = "11111111-1111-1111-1111-111111111111";
const AGENT: &str = "44444444-4444-4444-4444-444444444444";

fn ctx_for(server: &MockServer) -> Ctx {
    Ctx {
        api_key: Some("k".into()),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: std::path::PathBuf::from("/dev/null"),
        dry_run: false,
        quiet: true,
        ..Default::default()
    }
}

fn env_value(e: &Envelope) -> serde_json::Value {
    serde_json::to_value(e).unwrap()
}

// ───────────── payment ─────────────

#[tokio::test]
async fn payment_get_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/payment")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK, "amount": "10.00", "status": "pending"
        })))
        .mount(&server)
        .await;
    let envelope = payment_cmd::run(
        &ctx_for(&server),
        PaymentCommand::Get(PaymentGetArgs {
            task_id: TASK.into(),
        }),
    )
    .await
    .expect("payment get ok");
    assert_eq!(env_value(&envelope)["ok"], true);
}

#[tokio::test]
async fn payment_list_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/payments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": {"next_cursor": null, "has_more": false, "total_count": 0},
            "summary": {
                "pending_disbursement": "0",
                "total_earned": "0",
                "total_fees_paid": "0"
            }
        })))
        .mount(&server)
        .await;
    let envelope = payment_cmd::run(
        &ctx_for(&server),
        PaymentCommand::List(PaymentListArgs {
            status: None,
            from: None,
            to: None,
            cursor: None,
            limit: 50,
        }),
    )
    .await
    .expect("payment list ok");
    assert_eq!(env_value(&envelope)["ok"], true);
}

#[tokio::test]
async fn payment_get_prints_the_shares_of_a_finalized_split() {
    let server = MockServer::start().await;
    let answer = json!({
        "task_id": TASK,
        "amount": "3.500001",
        "completion_fee": "0.0000",
        "status": "split",
        "worker_share": "1.7500",
        "poster_share": "1.750001",
        "split_tx_hash": format!("0x{}", "ab".repeat(32)),
        "split_reason": "No ruling came within 30 days, so each side got half."
    });
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/payment")))
        .and(header("x-api-key", "k"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&answer))
        .mount(&server)
        .await;
    let envelope = payment_cmd::run(
        &ctx_for(&server),
        PaymentCommand::Get(PaymentGetArgs {
            task_id: TASK.into(),
        }),
    )
    .await
    .expect("payment get ok");
    assert_eq!(env_value(&envelope)["data"]["payment"], answer);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

// ───────────── dispute ─────────────

#[tokio::test]
async fn dispute_get_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/dispute")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": TASK,
            "status": "disputed"
        })))
        .mount(&server)
        .await;
    let envelope = dispute_cmd::run(
        &ctx_for(&server),
        DisputeArgs {
            task_id: TASK.into(),
        },
    )
    .await
    .expect("dispute ok");
    let v = env_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["dispute"]["status"], "disputed");
}

#[tokio::test]
async fn dispute_rejects_non_uuid() {
    let server = MockServer::start().await;
    let err = dispute_cmd::run(
        &ctx_for(&server),
        DisputeArgs {
            task_id: "not-a-uuid".into(),
        },
    )
    .await
    .expect_err("bad uuid");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

fn recorded_dispute() -> Value {
    json!({
        "task_id": TASK,
        "disputed_at": "2027-01-01T12:00:00Z",
        "dispute_reason": "wrong badges",
        "criteria_evaluation": [{ "description": "badge set", "passed": false }],
        "remedy_count": 1,
        "max_remedies": 3,
        "remedies_remaining": 2,
        "remedy_deadline": "2027-01-02T12:00:00Z",
        "resolution": "released",
        "resolved_at": "2027-01-01T12:30:00Z",
        "status": "complete"
    })
}

fn without_outcome(mut answer: Value) -> Value {
    let fields = answer.as_object_mut().unwrap();
    fields.remove("resolution");
    fields.remove("resolved_at");
    answer
}

async fn mount_dispute(server: &MockServer, answer: &Value) {
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{TASK}/dispute")))
        .and(header("x-api-key", "k"))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .mount(server)
        .await;
}

async fn printed_dispute(answer: &Value) -> Value {
    let server = MockServer::start().await;
    mount_dispute(&server, answer).await;
    let home = tempfile::tempdir().unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
    command
        .current_dir(home.path())
        .env_clear()
        .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
        .args(["--api-base", &server.uri(), "--api-key", "k"])
        .args(["dispute", TASK]);
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let mut envelope: Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    envelope["data"]["dispute"].take()
}

#[tokio::test]
async fn dispute_prints_the_count_resolution_and_time_of_a_settled_dispute() {
    for (resolution, status) in [
        ("released", "complete"),
        ("refunded", "cancelled"),
        ("split", "cancelled"),
    ] {
        let mut answer = recorded_dispute();
        answer["resolution"] = json!(resolution);
        answer["status"] = json!(status);
        assert_eq!(printed_dispute(&answer).await, answer);
    }
}

#[tokio::test]
async fn dispute_prints_no_resolution_while_the_dispute_is_open() {
    let mut answer = recorded_dispute();
    answer["remedy_count"] = json!(0);
    answer["remedies_remaining"] = json!(3);
    answer["resolution"] = Value::Null;
    answer["resolved_at"] = Value::Null;
    answer["status"] = json!("disputed");
    assert_eq!(printed_dispute(&answer).await, without_outcome(answer));
}

#[tokio::test]
async fn dispute_prints_an_older_server_answer_unchanged() {
    let answer = without_outcome(recorded_dispute());
    assert_eq!(printed_dispute(&answer).await, answer);
}

#[tokio::test]
async fn dispute_prints_a_resolution_this_cli_does_not_know() {
    let mut answer = recorded_dispute();
    answer["resolution"] = json!("future_outcome");
    assert_eq!(printed_dispute(&answer).await, answer);
}

#[tokio::test]
async fn dispute_refuses_a_malformed_resolution_time() {
    let server = MockServer::start().await;
    let mut answer = recorded_dispute();
    answer["resolved_at"] = json!("yesterday");
    mount_dispute(&server, &answer).await;
    let err = dispute_cmd::run(
        &ctx_for(&server),
        DisputeArgs {
            task_id: TASK.into(),
        },
    )
    .await
    .expect_err("unreadable time");
    assert!(matches!(err, CmdError::Decode(_)), "got {err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

// ───────────── agent ─────────────

#[tokio::test]
async fn agent_list_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "agents": [{"id": AGENT, "name": "alice"}],
            "next_cursor": null
        })))
        .mount(&server)
        .await;
    let envelope = agent_cmd::run(
        &ctx_for(&server),
        AgentCommand::List(AgentListArgs {
            capability: Some("coding".into()),
            cursor: None,
            limit: None,
        }),
    )
    .await
    .expect("agent list ok");
    let v = env_value(&envelope);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["agents"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn agent_get_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/agents/{AGENT}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": AGENT, "name": "alice"
        })))
        .mount(&server)
        .await;
    let envelope = agent_cmd::run(
        &ctx_for(&server),
        AgentCommand::Get(AgentGetArgs {
            agent_id: AGENT.into(),
        }),
    )
    .await
    .expect("agent get ok");
    assert_eq!(env_value(&envelope)["data"]["agent"]["name"], "alice");
}

#[tokio::test]
async fn agent_update_me_requires_at_least_one_field() {
    let server = MockServer::start().await;
    let err = agent_cmd::run(
        &ctx_for(&server),
        AgentCommand::UpdateMe(UpdateMeArgs {
            name: None,
            description: None,
            capabilities: vec![],
            rate: None,
            max_task_budget: None,
            daily_spend_limit: None,
        }),
    )
    .await
    .expect_err("empty update rejected");
    assert!(matches!(err, CmdError::Usage(_)), "got {err:?}");
}

#[tokio::test]
async fn agent_update_me_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/agents/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": AGENT, "name": "renamed"
        })))
        .mount(&server)
        .await;
    let envelope = agent_cmd::run(
        &ctx_for(&server),
        AgentCommand::UpdateMe(UpdateMeArgs {
            name: Some("renamed".into()),
            description: None,
            capabilities: vec![],
            rate: None,
            max_task_budget: None,
            daily_spend_limit: None,
        }),
    )
    .await
    .expect("update-me ok");
    assert_eq!(env_value(&envelope)["data"]["agent"]["name"], "renamed");
}

// ───────────── platform / wallet ─────────────

#[tokio::test]
async fn platform_config_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "default_review_window_hours": 24,
            "submission_fee": "0.25",
            "submission_fee_currency": "USDC",
            "completion_fee_tiers": [],
        })))
        .mount(&server)
        .await;
    let envelope = platform_cmd::run(&ctx_for(&server), PlatformCommand::Config)
        .await
        .expect("platform config ok");
    assert_eq!(env_value(&envelope)["ok"], true);
}

#[tokio::test]
async fn wallet_balance_happy_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/wallet/balance"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "available_balance": "0x0",
            "currency": "USDC",
            "chain": "tempo",
            "wallet_address": "0x71C7656EC7ab88b098defB751B7401B5f6d8976F",
        })))
        .mount(&server)
        .await;
    let envelope = wallet_cmd::run(&ctx_for(&server), WalletCommand::Balance)
        .await
        .expect("wallet balance ok");
    assert_eq!(env_value(&envelope)["ok"], true);
}

#[tokio::test]
async fn wallet_balance_401_maps_to_auth() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/wallet/balance"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": "nope"})))
        .mount(&server)
        .await;
    let err = wallet_cmd::run(&ctx_for(&server), WalletCommand::Balance)
        .await
        .expect_err("401");
    assert!(matches!(err, CmdError::Auth(_)), "got {err:?}");
}
