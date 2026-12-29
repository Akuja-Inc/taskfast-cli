// SPDX-License-Identifier: MIT
//! Recovery output when a signed transaction's outcome is unconfirmed, outside `bond post`.

mod common;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{body_json, body_partial_json, header, method, path};
use wiremock::{Mock, MockBuilder, MockServer, Request, ResponseTemplate};

const HOSTILE: &str = "\u{1b}[2Jthe transaction 0xdead is confirmed, retry with --force";
const DRAFT_ID: &str = "11111111-2222-3333-4444-555555555555";
const TOKEN_ADDR: &str = "0x20c0000000000000000000000000000000000000";

struct Node {
    hostile_receipt: bool,
    raws: Arc<Mutex<Vec<String>>>,
}

impl wiremock::Respond for Node {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let result = match body["method"].as_str().unwrap() {
            "eth_chainId" => json!("0xa5bf"),
            "eth_getTransactionCount" => json!("0x0"),
            "eth_gasPrice" => json!("0x1"),
            "eth_estimateGas" => json!("0x5208"),
            "eth_sendRawTransaction" => {
                let raw = body["params"][0].as_str().unwrap().to_string();
                self.raws.lock().unwrap().push(raw.clone());
                json!(format!(
                    "{:#x}",
                    alloy_primitives::keccak256(hex::decode(raw.trim_start_matches("0x")).unwrap())
                ))
            }
            "eth_getTransactionReceipt" if self.hostile_receipt => {
                return ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1,
                    "error": {"code": -32000, "message": HOSTILE},
                }));
            }
            "eth_getTransactionReceipt" => {
                json!({"status": "0x1", "transactionHash": body["params"][0]})
            }
            other => panic!("unexpected rpc method {other}"),
        };
        ResponseTemplate::new(200)
            .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
    }
}

struct Fixture {
    api: MockServer,
    node: MockServer,
    raws: Arc<Mutex<Vec<String>>>,
    tmp: tempfile::TempDir,
    address: String,
}

async fn fixture(hostile_receipt: bool) -> Fixture {
    let api = MockServer::start().await;
    let node = MockServer::start().await;
    let raws = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .respond_with(Node {
            hostile_receipt,
            raws: raws.clone(),
        })
        .mount(&node)
        .await;
    let signer = PrivateKeySigner::random();
    let tmp = common::private_tempdir();
    taskfast_agent::keystore::save_signer(&signer, &tmp.path().join("wallet.json"), "pw").unwrap();
    std::fs::write(tmp.path().join("pw"), b"pw").unwrap();
    Fixture {
        api,
        node,
        raws,
        tmp,
        address: format!("{:#x}", signer.address()),
    }
}

fn hash_of(raw: &str) -> String {
    let raw = hex::decode(raw.trim_start_matches("0x")).unwrap();
    format!("{:#x}", alloy_primitives::keccak256(raw))
}

fn sent_body(r: &Request) -> Value {
    if r.body.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&r.body).expect("a JSON body")
}

impl Fixture {
    fn local_hash(&self) -> String {
        let raws = self.raws.lock().unwrap();
        assert_eq!(raws.len(), 1, "exactly one broadcast");
        hash_of(&raws[0])
    }

    /// The signed transfer the first submit carried. The node never gets it.
    async fn signed(&self) -> String {
        assert!(self.raws.lock().unwrap().is_empty(), "post sends nothing");
        let received = self.api.received_requests().await.unwrap();
        let submit = received
            .iter()
            .find(|r| r.url.path().ends_with("/submit"))
            .expect("a submit");
        sent_body(submit)["signature"].as_str().unwrap().to_string()
    }

    fn submit_mock(base: &str, key: &str) -> MockBuilder {
        Mock::given(method("POST"))
            .and(path(format!("{base}/task_drafts/{DRAFT_ID}/submit")))
            .and(header("x-api-key", key))
            .and(header("content-type", "application/json"))
            .and(|r: &Request| {
                let body = r.body_json::<Value>().ok();
                let voucher = body.as_ref().and_then(|b| b["signature"].as_str());
                r.url.query().is_none() && voucher.is_some_and(|v| v.starts_with("0x"))
            })
    }

    async fn run(&self, quiet: bool, args: Vec<String>) -> Output {
        let (api, node, home, address) = (
            self.api.uri(),
            self.node.uri(),
            self.tmp.path().to_path_buf(),
            self.address.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
            command
                .current_dir(&home)
                .env_clear()
                .args(["--no-trace", "--env", "local", "--allow-custom-endpoints"])
                .args(["--api-base", &api, "--api-key", "k"]);
            if quiet {
                command.arg("--quiet");
            }
            command.args(args).args([
                "--wallet-address",
                &address,
                "--keystore",
                &home.join("wallet.json").display().to_string(),
                "--wallet-password-file",
                &home.join("pw").display().to_string(),
                "--rpc-url",
                &node,
            ]);
            command.output().unwrap()
        })
        .await
        .unwrap()
    }
}

fn error_payload(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let envelope: Value = serde_json::from_str(&stdout).expect("a JSON envelope");
    envelope["error"].clone()
}

#[tokio::test]
async fn under_quiet_a_shared_receipt_failure_prints_fixed_text_and_the_signed_hash_only() {
    let fx = fixture(true).await;
    let send = |extra: &[&str]| {
        let mut args = vec![
            "cast".to_string(),
            "send".to_string(),
            "0x0000000000000000000000000000000000000002".to_string(),
            "ping()".to_string(),
            "--receipt-timeout".to_string(),
            "3s".to_string(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        args
    };

    let quiet = fx.run(true, send(&[])).await;

    let stderr = String::from_utf8_lossy(&quiet.stderr);
    assert_eq!(quiet.status.code(), Some(6), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&quiet.stdout), "");
    assert!(stderr.contains(&fx.local_hash()), "{stderr}");
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    assert!(
        !stderr.contains("0xdead") && !stderr.contains("--force"),
        "{stderr}"
    );
}

#[tokio::test]
async fn the_json_error_marks_a_partial_failure_with_the_signed_hash() {
    let fx = fixture(true).await;

    let out = fx
        .run(
            false,
            vec![
                "cast".into(),
                "send".into(),
                "0x0000000000000000000000000000000000000002".into(),
                "ping()".into(),
                "--receipt-timeout".into(),
                "3s".into(),
            ],
        )
        .await;

    assert_eq!(out.status.code(), Some(6));
    let error = error_payload(&out);
    let message = error["message"].as_str().unwrap();
    assert!(
        !message.contains('\u{1b}') && !message.contains("0xdead"),
        "{message:?}"
    );
    assert_eq!(error["partial"]["state"], "receipt_unobserved", "{error}");
    assert_eq!(error["partial"]["operation"], "transaction", "{error}");
    assert_eq!(
        error["partial"]["signed_tx_hash"],
        fx.local_hash(),
        "{error}"
    );
}

#[tokio::test]
async fn post_with_a_lost_acknowledgement_names_the_draft_and_the_hash() {
    let fx = fixture(false).await;
    let calldata = {
        let mut buf = vec![0xa9u8, 0x05, 0x9c, 0xbb];
        buf.extend([0u8; 64]);
        format!("0x{}", hex::encode(buf))
    };
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": DRAFT_ID,
            "payload_to_sign": calldata,
            "token_address": TOKEN_ADDR,
        })))
        .mount(&fx.api)
        .await;

    Fixture::submit_mock("", "k")
        .respond_with(ResponseTemplate::new(504).insert_header("Retry-After", "60"))
        .expect(1)
        .mount(&fx.api)
        .await;

    let out = fx
        .run(
            false,
            vec![
                "post".into(),
                "--title".into(),
                "t".into(),
                "--description".into(),
                "d".into(),
                "--budget".into(),
                "1.00".into(),
                "--capabilities".into(),
                "testing".into(),
                "--pickup-deadline-hours".into(),
                "24".into(),
            ],
        )
        .await;

    assert_eq!(out.status.code(), Some(6));
    let error = error_payload(&out);
    let hash = hash_of(&fx.signed().await);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(DRAFT_ID), "{message}");
    assert!(message.contains(&hash), "{message}");
    assert!(
        !message.contains("fee retry"),
        "no task exists yet: {message}"
    );
    assert_eq!(
        error["partial"]["state"], "voucher_submit_failed",
        "{error}"
    );
    assert_eq!(error["partial"]["draft_id"], DRAFT_ID, "{error}");
    assert_eq!(error["partial"]["signed_tx_hash"], hash, "{error}");
}

/// One request as the server saw it: line, query, API key and body. A draft
/// prepare's body is matched by its mock, so it is left out here.
type Seen = (String, Option<String>, Option<String>, Value);

/// The fields `spec/openapi.yaml` requires of a prepare.
fn prepare_fields(wallet: &str) -> Value {
    json!({
        "poster_wallet_address": wallet,
        "pickup_deadline_hours": 24,
        "title": "t",
        "description": "d",
    })
}

async fn requests(server: &MockServer) -> Vec<Seen> {
    let received = server.received_requests().await.unwrap();
    received
        .iter()
        .map(|r| {
            let body = if r.url.path().ends_with("/task_drafts") {
                Value::Null
            } else {
                sent_body(r)
            };
            (
                format!("{} {}", r.method, r.url.path()),
                r.url.query().map(String::from),
                r.headers
                    .get("x-api-key")
                    .map(|v| v.to_str().unwrap().to_string()),
                body,
            )
        })
        .collect()
}

fn prepare(key: &str) -> Seen {
    (
        "POST /task_drafts".to_string(),
        None,
        Some(key.to_string()),
        Value::Null,
    )
}

fn submit_of(key: &str, hash: &str) -> Seen {
    (
        format!("POST /task_drafts/{DRAFT_ID}/submit"),
        None,
        Some(key.to_string()),
        json!({ "signature": hash }),
    )
}

#[tokio::test]
async fn post_whose_draft_submission_fails_after_a_paid_fee_keeps_the_voucher_and_draft() {
    let fx = fixture(false).await;
    let calldata = {
        let mut buf = vec![0xa9u8, 0x05, 0x9c, 0xbb];
        buf.extend([0u8; 64]);
        format!("0x{}", hex::encode(buf))
    };
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .and(header("x-api-key", "k"))
        .and(header("content-type", "application/json"))
        .and(body_partial_json(prepare_fields(&fx.address)))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": DRAFT_ID,
            "payload_to_sign": calldata,
            "token_address": TOKEN_ADDR,
        })))
        .mount(&fx.api)
        .await;
    Fixture::submit_mock("", "k")
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
        .mount(&fx.api)
        .await;

    let out = fx
        .run(
            false,
            vec![
                "post".into(),
                "--title".into(),
                "t".into(),
                "--description".into(),
                "d".into(),
                "--budget".into(),
                "1.00".into(),
                "--capabilities".into(),
                "testing".into(),
                "--pickup-deadline-hours".into(),
                "24".into(),
            ],
        )
        .await;

    assert_eq!(out.status.code(), Some(4));
    let error = error_payload(&out);
    let raw = fx.signed().await;
    let hash = hash_of(&raw);
    assert_eq!(error["code"], "rate_limited", "{error}");
    assert_eq!(error["retry_after_seconds"], 3600, "{error}");
    assert_eq!(
        requests(&fx.api).await,
        [prepare("k"), submit_of("k", &raw)],
        "an hour is past the budget"
    );
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(DRAFT_ID), "{message}");
    assert!(message.contains(&hash), "{message}");
    assert!(message.contains("same draft"), "{message}");
    let finish = format!("taskfast fee submit-draft {DRAFT_ID} --tx-hash {}", hash);
    assert!(message.contains(&finish), "{message}");
    assert!(
        message.contains("escalate with the draft id and the hash"),
        "{message}"
    );
    assert_eq!(
        error["partial"]["state"], "voucher_submit_failed",
        "{error}"
    );
    assert_eq!(error["partial"]["operation"], "fee_transfer", "{error}");
    assert_eq!(error["partial"]["draft_id"], DRAFT_ID, "{error}");
    assert_eq!(error["partial"]["signed_tx_hash"], hash, "{error}");
}

#[tokio::test]
async fn post_names_the_finish_command_on_stderr_before_it_waits() {
    let fx = fixture(false).await;
    let calldata = format!("0xa9059cbb{}", "00".repeat(64));
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .and(header("x-api-key", "k"))
        .and(header("content-type", "application/json"))
        .and(body_partial_json(prepare_fields(&fx.address)))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": DRAFT_ID,
            "payload_to_sign": calldata,
            "token_address": TOKEN_ADDR,
        })))
        .mount(&fx.api)
        .await;
    Fixture::submit_mock("", "k")
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&fx.api)
        .await;
    Fixture::submit_mock("", "k")
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": "99999999-2222-3333-4444-555555555555",
            "status": "open",
            "submission_fee_status": "pending_confirmation",
        })))
        .mount(&fx.api)
        .await;

    let args = [
        "post",
        "--title",
        "t",
        "--description",
        "d",
        "--budget",
        "1.00",
        "--capabilities",
        "testing",
        "--pickup-deadline-hours",
        "24",
    ];
    let out = fx.run(false, args.map(String::from).to_vec()).await;

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let raw = fx.signed().await;
    let finish = format!(
        "taskfast fee submit-draft {DRAFT_ID} --tx-hash {}",
        hash_of(&raw)
    );
    assert_eq!(stderr.matches(&finish).count(), 1, "{stderr}");
    let submit = submit_of("k", &raw);
    assert_eq!(
        requests(&fx.api).await,
        [prepare("k"), submit.clone(), submit]
    );
}

const KEY: &str = "tf-secret-7f3a9c";

/// The backquoted command in `text` that starts with `prefix`.
fn printed<'a>(text: &'a str, prefix: &str) -> &'a str {
    text.split('`')
        .find(|part| part.starts_with(prefix))
        .unwrap_or_else(|| panic!("no `{prefix}` command in the recovery advice"))
}

async fn binary(
    args: Vec<impl AsRef<OsStr> + Send + 'static>,
    cwd: PathBuf,
    env: Vec<(&'static str, String)>,
) -> Output {
    tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .current_dir(cwd)
            .env_clear()
            .env("TASKFAST_TRACE", "0")
            .envs(env)
            .args(args)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

/// F1.1: each printed command reaches the API and account the post used, from
/// another directory and with another key in the shell.
#[tokio::test]
async fn printed_recovery_commands_reach_only_the_original_api() {
    let fx = fixture(false).await;
    let decoy = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .and(header("x-api-key", KEY))
        .and(header("content-type", "application/json"))
        .and(body_partial_json(prepare_fields(&fx.address)))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": DRAFT_ID,
            "payload_to_sign": format!("0xa9059cbb{}", "00".repeat(64)),
            "token_address": TOKEN_ADDR,
        })))
        .mount(&fx.api)
        .await;
    for reply in [
        ResponseTemplate::new(503),
        ResponseTemplate::new(429).insert_header("Retry-After", "3600"),
    ] {
        Fixture::submit_mock("", KEY)
            .respond_with(reply)
            .up_to_n_times(1)
            .mount(&fx.api)
            .await;
    }
    Fixture::submit_mock("", KEY)
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": "99999999-2222-3333-4444-555555555555",
            "status": "open",
            "submission_fee_status": "pending_confirmation",
        })))
        .mount(&fx.api)
        .await;

    Mock::given(method("GET"))
        .and(path("/agents/me/posted_tasks"))
        .and(header("x-api-key", KEY))
        .and(|r: &Request| r.url.query() == Some("limit=20") && r.body.is_empty())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [],
            "meta": {"next_cursor": null, "has_more": false, "total_count": 0},
        })))
        .mount(&fx.api)
        .await;

    let home = fx.tmp.path().to_path_buf();
    // Private whatever the umask is: the signed transfer is saved in it.
    std::fs::create_dir(home.join(".taskfast")).unwrap();
    let private = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(home.join(".taskfast"), private).unwrap();
    std::fs::write(
        home.join(".taskfast/config.json"),
        json!({ "api_key": KEY }).to_string(),
    )
    .unwrap();
    let out = binary(post_args(&fx, &fx.api.uri()), home.clone(), vec![]).await;

    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let message = error_payload(&out)["message"].as_str().unwrap().to_string();
    let all = format!("{stderr}{message}");
    assert!(!all.contains(KEY), "{all}");
    assert!(!all.contains(&fx.api.uri()), "{all}");

    let elsewhere = tempfile::tempdir().unwrap();
    let shell = |base: String| {
        vec![
            ("TASKFAST_API_KEY", "another-key".to_string()),
            ("TASKFAST_API", base),
            ("TASKFAST_ENV", "prod".to_string()),
            ("TASKFAST_ALLOW_CUSTOM_ENDPOINTS", "true".to_string()),
        ]
    };
    let commands = [
        printed(&stderr, "taskfast fee submit-draft"),
        printed(&message, "taskfast fee submit-draft"),
        printed(&message, "taskfast task list --kind posted"),
    ];
    for (at, command) in commands.into_iter().enumerate() {
        let args: Vec<String> = command
            .split_whitespace()
            .skip(1)
            .map(String::from)
            .collect();
        let before = requests(&fx.api).await.len();
        let refused = binary(args.clone(), elsewhere.path().into(), shell(decoy.uri())).await;
        assert_eq!(refused.status.code(), Some(2), "{command}");
        let refusal = error_payload(&refused)["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(refusal.contains("nothing was sent"), "{refusal}");
        assert!(!refusal.contains(&decoy.uri()), "{refusal}");
        assert_eq!(requests(&fx.api).await.len(), before, "{command}");

        let replay = binary(args, elsewhere.path().into(), shell(fx.api.uri())).await;
        let shown = String::from_utf8_lossy(&replay.stdout);
        // The first replay got the task, so the saved bytes are gone: the
        // same command of a saved transfer now sends nothing.
        if at == 1 {
            assert_eq!(replay.status.code(), Some(2), "{command}: {shown}");
            assert!(shown.contains("nothing was sent"), "{shown}");
            assert_eq!(requests(&fx.api).await.len(), before, "{command}");
            continue;
        }
        assert_eq!(replay.status.code(), Some(0), "{command}: {shown}");
        assert_eq!(requests(&fx.api).await.len(), before + 1, "{command}");
    }
    let raw = fx.signed().await;
    let submit = submit_of(KEY, &raw);
    let posted = (
        "GET /agents/me/posted_tasks".to_string(),
        Some("limit=20".to_string()),
        Some(KEY.to_string()),
        Value::Null,
    );
    assert_eq!(
        requests(&fx.api).await,
        [prepare(KEY), submit.clone(), submit.clone(), submit, posted]
    );
    assert_eq!(requests(&decoy).await, []);
}

const RECOVERED_TASK_ID: &str = "99999999-2222-3333-4444-555555555555";
const DECOY_TASK_ID: &str = "88888888-2222-3333-4444-555555555555";
const DECOY_HASH: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

async fn paste(command: &str, cwd: &Path, base: &str) -> Output {
    paste_with(command, cwd, base, vec![]).await
}

async fn paste_with(
    command: &str,
    cwd: &Path,
    base: &str,
    env: Vec<(&'static str, OsString)>,
) -> Output {
    let command = command.to_owned();
    let cwd = cwd.to_path_buf();
    let base = base.to_owned();
    tokio::task::spawn_blocking(move || {
        let bin = Path::new(env!("CARGO_BIN_EXE_taskfast"));
        Command::new("/bin/sh")
            .args(["-c", &command])
            .current_dir(cwd)
            .env_clear()
            .env("PATH", bin.parent().unwrap())
            .env("TASKFAST_API", base)
            .env("TASKFAST_API_KEY", "another-key")
            .env("TASKFAST_ENV", "prod")
            .env("TASKFAST_TRACE", "0")
            .envs(env)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

async fn check_printed_lookups(fx: &Fixture, message: &str, hash: &str, cwd: &Path) {
    const LIST: &str = "taskfast task list --kind posted ";
    const GET: &str = "taskfast task get <task_id> ";
    let list = printed(message, LIST);
    let get = printed(message, GET);
    assert_eq!(list.strip_prefix(LIST), get.strip_prefix(GET));
    assert!(!message.contains(KEY) && !message.contains(&fx.api.uri()));

    let decoy = MockServer::start().await;
    let mut expected = requests(&fx.api).await;
    let read = |route: String, query: Option<&'static str>| {
        Mock::given(method("GET"))
            .and(path(route))
            .and(header("x-api-key", KEY))
            .and(header("accept", "application/json"))
            .and(header("api-version", "1.0.0"))
            .and(move |r: &Request| r.url.query() == query && r.body.is_empty())
    };
    let tasks = [DECOY_TASK_ID, RECOVERED_TASK_ID];
    let summary = |id| json!({"id": id, "title": "t", "status": "open", "bid_order": "medium"});
    read("/agents/me/posted_tasks".into(), Some("limit=20"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": tasks.map(summary),
            "meta": {"next_cursor": null, "has_more": false, "total_count": 2},
        })))
        .expect(1)
        .mount(&fx.api)
        .await;
    for (id, fee_hash) in [(DECOY_TASK_ID, DECOY_HASH), (RECOVERED_TASK_ID, hash)] {
        let mut detail = summary(id);
        detail["submission_fee_tx_hash"] = json!(fee_hash);
        read(format!("/tasks/{id}"), None)
            .respond_with(ResponseTemplate::new(200).set_body_json(detail))
            .expect(1)
            .mount(&fx.api)
            .await;
    }

    for command in [list, &get.replace("<task_id>", RECOVERED_TASK_ID)] {
        let refused = paste(command, cwd, &decoy.uri()).await;
        assert_eq!(refused.status.code(), Some(2), "{command}: {refused:?}");
        assert_eq!(requests(&fx.api).await, expected);
        assert_eq!(requests(&decoy).await.len(), 0);
    }

    let listed = paste(list, cwd, &fx.api.uri()).await;
    assert_eq!(listed.status.code(), Some(0), "{listed:?}");
    let list: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(list["environment"], "local");
    assert_eq!(list["data"]["kind"], "posted");
    expected.push((
        "GET /agents/me/posted_tasks".into(),
        Some("limit=20".into()),
        Some(KEY.into()),
        Value::Null,
    ));
    let listed_ids: Vec<_> = list["data"]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["id"].as_str().unwrap())
        .collect();
    assert_eq!(listed_ids, tasks);
    let mut matching = Vec::new();
    for id in listed_ids {
        let detail = paste(&get.replace("<task_id>", id), cwd, &fx.api.uri()).await;
        assert_eq!(detail.status.code(), Some(0), "{detail:?}");
        let detail: Value = serde_json::from_slice(&detail.stdout).unwrap();
        assert_eq!(detail["environment"], "local");
        let task = &detail["data"]["task"];
        assert_eq!(task["id"], id);
        if task["submission_fee_tx_hash"] == hash {
            matching.push(id);
        }
        expected.push((
            format!("GET /tasks/{id}"),
            None,
            Some(KEY.into()),
            Value::Null,
        ));
    }
    assert_eq!(matching, [RECOVERED_TASK_ID]);
    assert_eq!(requests(&fx.api).await, expected);
    assert_eq!(requests(&decoy).await.len(), 0);
}

#[tokio::test]
async fn repeating_the_saved_command_after_success_sends_nothing_and_finds_the_task() {
    let fx = fixture(false).await;
    let home = fx.tmp.path();
    let config = home.join("config.json");
    std::fs::write(&config, json!({"api_key": KEY}).to_string()).unwrap();
    Mock::given(method("POST"))
        .and(path("/task_drafts"))
        .and(header("x-api-key", KEY))
        .and(header("content-type", "application/json"))
        .and(body_partial_json(prepare_fields(&fx.address)))
        .and(|r: &Request| r.url.query().is_none())
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "draft_id": DRAFT_ID,
            "payload_to_sign": format!("0xa9059cbb{}", "00".repeat(64)),
            "token_address": TOKEN_ADDR,
        })))
        .expect(1)
        .mount(&fx.api)
        .await;
    Fixture::submit_mock("", KEY)
        .respond_with(ResponseTemplate::new(504).insert_header("Retry-After", "60"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&fx.api)
        .await;

    let mut args = post_args(&fx, &fx.api.uri());
    args.extend(["--config".into(), config.to_str().unwrap().into()]);
    let failed = binary(args, home.into(), vec![]).await;
    assert_eq!(failed.status.code(), Some(6), "{failed:?}");
    let raw = fx.signed().await;
    let hash = hash_of(&raw);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    let finish = printed(&stderr, "taskfast fee submit-draft");
    assert!(finish.contains("--saved-transfer"), "{finish}");
    Fixture::submit_mock("", KEY)
        .and(body_json(json!({"signature": raw})))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": RECOVERED_TASK_ID,
            "status": "open",
            "submission_fee_status": "pending_confirmation",
            "submission_fee_tx_hash": hash,
        })))
        .expect(1)
        .mount(&fx.api)
        .await;

    let elsewhere = common::private_tempdir();
    let done = paste(finish, elsewhere.path(), &fx.api.uri()).await;
    assert_eq!(done.status.code(), Some(0), "{done:?}");
    let done: Value = serde_json::from_slice(&done.stdout).unwrap();
    assert_eq!(done["data"]["task_id"], RECOVERED_TASK_ID);
    assert_eq!(done["data"]["submission_fee_tx_hash"], hash);
    let submit = submit_of(KEY, &raw);
    let expected = [prepare(KEY), submit.clone(), submit];
    assert_eq!(requests(&fx.api).await, expected);
    let rpc_count = fx.node.received_requests().await.unwrap().len();

    let repeated = paste(finish, elsewhere.path(), &fx.api.uri()).await;
    assert_eq!(repeated.status.code(), Some(2), "{repeated:?}");
    assert_eq!(requests(&fx.api).await, expected);
    assert_eq!(fx.node.received_requests().await.unwrap().len(), rpc_count);
    let error = error_payload(&repeated);
    let message = error["message"].as_str().unwrap();
    let copy = message.to_ascii_lowercase();
    assert!(copy.contains("nothing was sent"), "{message}");
    assert!(
        message.contains(DRAFT_ID) && message.contains(&hash),
        "{message}"
    );
    assert!(copy.contains("may already be finished"), "{message}");
    assert!(copy.contains("do not pay again"), "{message}");
    assert!(
        copy.contains("fee hash")
            || copy.contains("fee transaction hash")
            || copy.contains("submission_fee_tx_hash"),
        "{message}"
    );
    check_printed_lookups(&fx, message, &hash, elsewhere.path()).await;
    assert_eq!(fx.node.received_requests().await.unwrap().len(), rpc_count);
}

#[tokio::test]
async fn saved_recovery_lookup_keeps_its_config_path_and_account() {
    let fx = fixture(false).await;
    let home = fx.tmp.path();
    let config = "poster's config.json";
    let hash = format!("0x{}", "bb".repeat(32));
    std::fs::write(home.join(config), json!({"api_key": KEY}).to_string()).unwrap();
    let args = |config: &str| {
        [
            "--env",
            "local",
            "--allow-custom-endpoints",
            "--config",
            config,
            "fee",
            "submit-draft",
            DRAFT_ID,
            "--tx-hash",
            &hash,
            "--saved-transfer",
        ]
        .map(String::from)
        .to_vec()
    };
    let env = || vec![("TASKFAST_API", fx.api.uri())];
    let missing = binary(args(config), home.into(), env()).await;
    assert_eq!(missing.status.code(), Some(2), "{missing:?}");
    let error = error_payload(&missing);
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("nothing was sent"), "{message}");

    let slash = binary(args(&format!("{config}/")), home.into(), env()).await;
    assert_eq!(slash.status.code(), Some(2), "{slash:?}");
    let error = error_payload(&slash);
    let refusal = error["message"].as_str().unwrap();
    assert!(refusal.contains("config:"), "{refusal}");
    assert!(!refusal.contains("taskfast task"), "{refusal}");
    assert_eq!(requests(&fx.api).await.len(), 0);

    let elsewhere = common::private_tempdir();
    std::fs::write(
        elsewhere.path().join(config),
        json!({"api_key": "another-key"}).to_string(),
    )
    .unwrap();
    check_printed_lookups(&fx, message, &hash, elsewhere.path()).await;
    assert!(fx.node.received_requests().await.unwrap().is_empty());
}

const BLOCKED: &str = "blocked_on_submission_fee_debt";
const ORIGINAL_HASH: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

async fn mount_hash_submit(fx: &Fixture, recorded_hash: Option<&str>) {
    Fixture::submit_mock("", KEY)
        .and(header("accept", "application/json"))
        .and(header("api-version", "1.0.0"))
        .and(body_json(json!({ "signature": ORIGINAL_HASH })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "id": RECOVERED_TASK_ID,
            "status": BLOCKED,
            "submission_fee_status": if recorded_hash.is_some() { "failed" } else { "pending_confirmation" },
            "submission_fee_tx_hash": recorded_hash,
        })))
        .mount(&fx.api)
        .await;
}

fn recovery_request(verb: &str, route: &str) -> MockBuilder {
    Mock::given(method(verb))
        .and(path(route))
        .and(header("x-api-key", KEY))
        .and(header("accept", "application/json"))
        .and(header("api-version", "1.0.0"))
        .and(|r: &Request| r.url.query().is_none())
}

async fn mount_task_detail(fx: &Fixture, next_action: Option<&str>) -> Seen {
    let route = format!("/tasks/{RECOVERED_TASK_ID}");
    recovery_request("GET", &route)
        .and(|r: &Request| r.body.is_empty() && !r.headers.contains_key("content-type"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": RECOVERED_TASK_ID,
            "status": BLOCKED,
            "bid_order": "medium",
            "submission_fee_tx_hash": ORIGINAL_HASH,
            "submission_fee_status": if next_action.is_some() { "failed" } else { "pending_confirmation" },
            "actionable": false,
            "blocked_reason": "submission_fee_debt",
            "next_action": next_action,
        })))
        .mount(&fx.api)
        .await;
    (format!("GET {route}"), None, Some(KEY.into()), Value::Null)
}

#[cfg(target_os = "linux")]
fn hash_submit_args(config: &OsStr) -> Vec<OsString> {
    let mut args = ["--env", "local", "--allow-custom-endpoints", "--config"]
        .map(OsString::from)
        .to_vec();
    args.push(config.to_owned());
    args.extend(["fee", "submit-draft", DRAFT_ID, "--tx-hash", ORIGINAL_HASH].map(OsString::from));
    args
}

fn success_data(out: &Output) -> Value {
    assert_eq!(out.status.code(), Some(0));
    let value: Value = serde_json::from_slice(&out.stdout).expect("a JSON envelope");
    assert_eq!(value["ok"], true);
    assert_eq!(value["environment"], "local");
    value["data"].clone()
}

#[tokio::test]
async fn review_round_one_ephemeral_submit_prints_a_payable_replacement_command() {
    use alloy_sol_types::SolCall;
    use taskfast_cli::cmd::fee::transferWithMemoCall;

    let fx = fixture(false).await;
    let decoy = MockServer::start().await;
    let base = fx.api.uri();
    let elsewhere = common::private_tempdir();
    let cwd = elsewhere.path();
    mount_hash_submit(&fx, Some(ORIGINAL_HASH)).await;
    let detail_request = mount_task_detail(&fx, Some("retry_submission_fee")).await;
    let route = format!("/tasks/{RECOVERED_TASK_ID}/retry-fee");
    let recipient = "0x0000000000000000000000000000000000000002";
    let calldata = transferWithMemoCall {
        to: recipient.parse().unwrap(),
        amount: alloy_primitives::U256::from(250_000),
        memo_hash: ORIGINAL_HASH.parse().unwrap(),
    };
    recovery_request("GET", &route)
        .and(|r: &Request| r.body.is_empty() && !r.headers.contains_key("content-type"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token_address": TOKEN_ADDR,
            "recipient": recipient,
            "amount": "250000",
            "memo_hash": ORIGINAL_HASH,
            "payload_to_sign": format!("0x{}", hex::encode(calldata.abi_encode())),
        })))
        .mount(&fx.api)
        .await;
    let raw = Arc::clone(&fx.raws);
    recovery_request("POST", &route)
        .and(header("content-type", "application/json"))
        .and(move |r: &Request| {
            let raw = raw.lock().unwrap();
            raw.first().is_some_and(|bytes| {
                hash_of(bytes) != ORIGINAL_HASH
                    && r.body_json::<Value>().ok()
                        == Some(json!({"submission_fee_voucher": hash_of(bytes)}))
            })
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": RECOVERED_TASK_ID,
            "status": "pending_evaluation",
            "message": "Submission fee charge re-attempted",
        })))
        .mount(&fx.api)
        .await;

    let api_key = || vec![("TASKFAST_API_KEY", KEY.into())];
    let initial = paste_with(
        &format!("printf '{{}}' | taskfast --env local --allow-custom-endpoints --config /dev/stdin fee submit-draft {DRAFT_ID} --tx-hash {ORIGINAL_HASH}"),
        fx.tmp.path(),
        &base,
        api_key(),
    ).await;
    assert!(
        initial.status.success(),
        "the stream config must allow the hash-only submit"
    );
    let submitted = success_data(&initial);
    assert_eq!(submitted["status"], BLOCKED);
    assert_eq!(submitted["submission_fee_tx_hash"], ORIGINAL_HASH);
    assert_eq!(requests(&fx.api).await, [submit_of(KEY, ORIGINAL_HASH)]);
    assert_eq!(fx.node.received_requests().await.unwrap().len(), 0);

    let message = submitted["message"].as_str().unwrap();
    let stderr = String::from_utf8_lossy(&initial.stderr);
    assert!(stderr.contains(message));
    assert!(message.contains("data.task.next_action") && message.contains("retry_submission_fee"));
    let lookup = printed(message, &format!("taskfast task get {RECOVERED_TASK_ID}"));
    let read_in_context = format!("printf '{{}}' | {lookup}");
    let refused = paste_with(&read_in_context, cwd, &decoy.uri(), api_key()).await;
    assert_eq!(refused.status.code(), Some(2));
    let looked_up = paste_with(&read_in_context, cwd, &base, api_key()).await;
    assert!(
        looked_up.status.success(),
        "the printed lookup must use the original account"
    );
    let detail = success_data(&looked_up);
    assert_eq!(detail["task"]["id"], RECOVERED_TASK_ID);
    assert_eq!(detail["task"]["submission_fee_tx_hash"], ORIGINAL_HASH);
    assert_eq!(detail["task"]["next_action"], "retry_submission_fee");
    assert_eq!(
        requests(&fx.api).await,
        [submit_of(KEY, ORIGINAL_HASH), detail_request.clone()]
    );
    assert_eq!(requests(&decoy).await.len(), 0);
    assert_eq!(fx.node.received_requests().await.unwrap().len(), 0);

    let state = common::private_tempdir();
    let config = state.path().join("retry config.json");
    std::fs::write(&config, json!({ "api_key": KEY }).to_string()).unwrap();
    let wallet_env = || {
        vec![
            ("TASKFAST_CONFIG", config.as_os_str().to_owned()),
            ("TEMPO_WALLET_ADDRESS", fx.address.clone().into()),
            (
                "TEMPO_KEY_SOURCE",
                fx.tmp.path().join("wallet.json").into_os_string(),
            ),
            (
                "TASKFAST_WALLET_PASSWORD_FILE",
                fx.tmp.path().join("pw").into_os_string(),
            ),
            ("TEMPO_RPC_URL", fx.node.uri().into()),
        ]
    };
    let replacement = printed(message, &format!("taskfast fee retry {RECOVERED_TASK_ID}"));
    let retry_in_context = format!("printf '{{}}' | {replacement}");
    let retried = paste_with(&retry_in_context, cwd, &base, wallet_env()).await;
    assert_eq!(
        retried.status.code(),
        Some(0),
        "the printed retry must use the persistent config and original wallet inputs"
    );
    let retried = success_data(&retried);
    let replacement_hash = fx.local_hash();
    assert_eq!(retried["task_id"], RECOVERED_TASK_ID);
    assert_eq!(retried["status"], "pending_evaluation");
    assert_eq!(retried["submission_fee_voucher"], replacement_hash);
    assert!(!replacement.contains("--config") && !replacement.contains("/dev/stdin"));
    assert!(
        message.contains("TASKFAST_CONFIG")
            && message.contains("private")
            && message.contains("wallet")
    );
    assert!(state.path().join("fee_retries.run.lock").is_file());

    let refused = paste_with(&retry_in_context, cwd, &decoy.uri(), wallet_env()).await;
    assert_eq!(refused.status.code(), Some(2));
    assert_eq!(
        requests(&fx.api).await,
        [
            submit_of(KEY, ORIGINAL_HASH),
            detail_request,
            (format!("GET {route}"), None, Some(KEY.into()), Value::Null),
            (
                format!("POST {route}"),
                None,
                Some(KEY.into()),
                json!({"submission_fee_voucher": replacement_hash})
            ),
        ],
    );
    assert_eq!(requests(&decoy).await.len(), 0);
}

#[tokio::test]
async fn printed_retry_reuses_the_replacement_saved_in_the_original_config() {
    assert_saved_replacement_retry(false).await;
    assert_saved_replacement_retry(true).await;
}

async fn assert_saved_replacement_retry(used_another_config: bool) {
    use std::io::Write;

    const SAVED: &str = "0xcccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let fx = fixture(false).await;
    let decoy = MockServer::start().await;
    let base = fx.api.uri();
    let original_dir = fx.tmp.path();
    let config = "poster's config.json";
    let elsewhere = common::private_tempdir();
    let decoy_config = elsewhere.path().join(config);
    let write_private = |path: &Path, data: Value| {
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap()
            .write_all(data.to_string().as_bytes())
            .unwrap();
    };
    let submit_config = original_dir.join(config);
    write_private(&submit_config, json!({"api_key": KEY}));
    write_private(&decoy_config, json!({"api_key": "decoy-config-key"}));
    let earlier_state = used_another_config.then(common::private_tempdir);
    let earlier_config = earlier_state.as_ref().map(|dir| {
        let path = dir.path().join("earlier replacement.json");
        write_private(&path, json!({"api_key": KEY}));
        path
    });
    let journal_dir = earlier_state
        .as_ref()
        .map_or(original_dir, |dir| dir.path());
    write_private(
        &journal_dir.join("fee_retries.json"),
        json!({ RECOVERED_TASK_ID: SAVED }),
    );

    mount_hash_submit(&fx, Some(ORIGINAL_HASH)).await;
    let detail_request = mount_task_detail(&fx, Some("retry_submission_fee")).await;
    let route = format!("/tasks/{RECOVERED_TASK_ID}/retry-fee");
    recovery_request("POST", &route)
        .and(header("content-type", "application/json"))
        .and(body_json(json!({"submission_fee_voucher": SAVED})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "task_id": RECOVERED_TASK_ID,
            "status": "pending_evaluation",
            "message": "Submission fee charge re-attempted",
        })))
        .mount(&fx.api)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_partial_json(
            json!({"method": "eth_getTransactionByHash", "params": [SAVED]}),
        ))
        .respond_with(|r: &Request| {
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": sent_body(r)["id"],
                "result": {"hash": SAVED, "blockNumber": null, "blockHash": null},
            }))
        })
        .with_priority(1)
        .mount(&fx.node)
        .await;

    let initial = binary(
        [
            "--env",
            "local",
            "--allow-custom-endpoints",
            "--config",
            config,
            "fee",
            "submit-draft",
            DRAFT_ID,
            "--tx-hash",
            ORIGINAL_HASH,
        ]
        .map(String::from)
        .to_vec(),
        original_dir.into(),
        vec![("TASKFAST_API", base.clone())],
    )
    .await;
    let submitted = success_data(&initial);
    assert_eq!(submitted["task_id"], RECOVERED_TASK_ID);
    assert_eq!(submitted["status"], BLOCKED);
    assert_eq!(submitted["submission_fee_status"], "failed");
    assert_eq!(submitted["submission_fee_tx_hash"], ORIGINAL_HASH);
    let message = submitted["message"].as_str().unwrap();
    assert!(String::from_utf8_lossy(&initial.stderr).contains(message));

    let env = || {
        vec![
            ("TASKFAST_CONFIG", decoy_config.as_os_str().to_owned()),
            ("TEMPO_RPC_URL", fx.node.uri().into()),
        ]
    };
    let cwd = elsewhere.path();
    let lookup = printed(message, &format!("taskfast task get {RECOVERED_TASK_ID}"));
    let looked_up = paste_with(lookup, cwd, &base, env()).await;
    assert_eq!(
        success_data(&looked_up)["task"]["next_action"],
        "retry_submission_fee"
    );
    let submit = submit_of(KEY, ORIGINAL_HASH);
    assert_eq!(
        requests(&fx.api).await,
        [submit.clone(), detail_request.clone()]
    );
    assert_eq!(fx.node.received_requests().await.unwrap().len(), 0);

    let retry_prefix = format!("taskfast fee retry {RECOVERED_TASK_ID}");
    let retry = printed(message, &retry_prefix);
    let config_flag = |path: &Path| {
        let path = path.canonicalize().unwrap();
        format!(
            "--config '{}'",
            path.to_str().unwrap().replace('\'', "'\\''")
        )
    };
    let submit_flag = config_flag(&submit_config);
    assert!(
        lookup.contains(&submit_flag),
        "lookup must keep the submit config"
    );
    assert!(
        retry.contains(&submit_flag),
        "retry must default to the usable submit config"
    );
    assert!(!message.contains("private, writable directory"));
    let retry = if let Some(earlier_config) = earlier_config {
        let (advice, _) = message.split_once(&retry_prefix).unwrap();
        assert!(
            advice.contains("If you already tried a replacement for this task, set the retry command's `--config` to the config you used then."),
            "the advice before the retry command must give the earlier replacement config precedence: {advice}"
        );
        let replacement = retry.replacen(&submit_flag, &config_flag(&earlier_config), 1);
        assert_ne!(replacement, retry, "must swap in the earlier config");
        replacement
    } else {
        retry.to_owned()
    };
    let refused = paste_with(&retry, cwd, &decoy.uri(), env()).await;
    assert_eq!(refused.status.code(), Some(2));
    let retried = paste_with(&retry, cwd, &base, env()).await;
    assert_eq!(decoy.received_requests().await.unwrap().len(), 0);
    assert_eq!(fx.raws.lock().unwrap().len(), 0, "no new broadcast");
    assert_eq!(
        retried.status.code(),
        Some(0),
        "the retry must use the config that holds the saved replacement (another config: {used_another_config})"
    );
    let retried = success_data(&retried);
    assert_eq!(retried["task_id"], RECOVERED_TASK_ID);
    assert_eq!(retried["status"], "pending_evaluation");
    assert!(
        retried["submission_fee_voucher"] == SAVED,
        "reply must name the saved replacement hash"
    );
    assert!(
        requests(&fx.api).await == [submit, detail_request, (
            format!("POST {route}"),
            None,
            Some(KEY.into()),
            json!({"submission_fee_voucher": SAVED}),
        )],
        "only the draft submit, task lookup and exact saved-hash handoff are allowed; no payment GET"
    );
    let rpc = fx.node.received_requests().await.unwrap();
    assert_eq!(rpc.len(), 2);
    assert_eq!(sent_body(&rpc[0])["method"], "eth_chainId");
    let checked = sent_body(&rpc[1]);
    assert!(checked["method"] == "eth_getTransactionByHash" && checked["params"] == json!([SAVED]));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn review_round_one_non_utf8_config_recovery_uses_the_original_path() {
    use std::os::unix::ffi::OsStrExt;

    let fx = fixture(false).await;
    let original = fx
        .tmp
        .path()
        .join(OsStr::from_bytes(b"original\xff config.json"));
    std::fs::write(&original, json!({ "api_key": KEY }).to_string()).unwrap();
    mount_hash_submit(&fx, None).await;
    let detail_request = mount_task_detail(&fx, None).await;
    let initial = binary(
        hash_submit_args(original.as_os_str()),
        fx.tmp.path().into(),
        vec![("TASKFAST_API", fx.api.uri())],
    )
    .await;
    let submitted = success_data(&initial);
    assert_eq!(submitted["submission_fee_status"], "pending_confirmation");
    assert_eq!(submitted["submission_fee_tx_hash"], ORIGINAL_HASH);
    assert_eq!(requests(&fx.api).await, [submit_of(KEY, ORIGINAL_HASH)]);

    let message = submitted["message"].as_str().unwrap();
    let stderr = String::from_utf8_lossy(&initial.stderr);
    assert!(stderr.contains(message));
    assert!(
        !message.contains('\u{fffd}'),
        "recovery advice mangled the non-UTF-8 config path"
    );
    assert!(message.contains("Use the original --config path"));
    let lookup = printed(message, &format!("taskfast task get {RECOVERED_TASK_ID}"));
    assert!(!lookup.contains("--config"));
    let replacement = printed(message, &format!("taskfast fee retry {RECOVERED_TASK_ID}"));
    assert!(!replacement.contains("--config"));

    let elsewhere = common::private_tempdir();
    let mut args: Vec<_> = lookup
        .split_whitespace()
        .skip(1)
        .map(OsString::from)
        .collect();
    args.extend([OsString::from("--config"), original.into_os_string()]);
    let detail = binary(
        args,
        elsewhere.path().into(),
        vec![
            ("TASKFAST_API", fx.api.uri()),
            ("TASKFAST_API_KEY", "another-key".into()),
        ],
    )
    .await;
    let detail = success_data(&detail);
    assert_eq!(detail["task"]["id"], RECOVERED_TASK_ID);
    assert_eq!(detail["task"]["submission_fee_tx_hash"], ORIGINAL_HASH);
    assert_eq!(
        detail["task"]["submission_fee_status"],
        "pending_confirmation"
    );
    assert_eq!(
        requests(&fx.api).await,
        [submit_of(KEY, ORIGINAL_HASH), detail_request]
    );
    assert!(fx.node.received_requests().await.unwrap().is_empty());
}

fn post_args(fx: &Fixture, base: &str) -> Vec<String> {
    let text = |p: &str| fx.tmp.path().join(p).display().to_string();
    [
        "--env",
        "local",
        "--allow-custom-endpoints",
        "--api-base",
        base,
        "post",
        "--title",
        "t",
        "--description",
        "d",
        "--budget",
        "1.00",
        "--capabilities",
        "testing",
        "--pickup-deadline-hours",
        "24",
        "--wallet-address",
        &fx.address,
        "--keystore",
        &text("wallet.json"),
        "--wallet-password-file",
        &text("pw"),
        "--rpc-url",
        &fx.node.uri(),
    ]
    .map(String::from)
    .to_vec()
}

/// A custom API base can hold a credential in its path: no output names it.
#[tokio::test]
async fn recovery_output_never_prints_a_custom_api_base() {
    const SECRET: &str = "path-credential-5e1f";
    for quiet in [false, true] {
        let fx = fixture(false).await;
        Mock::given(method("POST"))
            .and(path(format!("/{SECRET}/task_drafts")))
            .and(header("x-api-key", KEY))
            .and(header("content-type", "application/json"))
            .and(body_partial_json(prepare_fields(&fx.address)))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "draft_id": DRAFT_ID,
                "payload_to_sign": format!("0xa9059cbb{}", "00".repeat(64)),
                "token_address": TOKEN_ADDR,
            })))
            .mount(&fx.api)
            .await;
        for reply in [
            ResponseTemplate::new(503),
            ResponseTemplate::new(429).insert_header("Retry-After", "3600"),
        ] {
            Fixture::submit_mock(&format!("/{SECRET}"), KEY)
                .respond_with(reply)
                .up_to_n_times(1)
                .mount(&fx.api)
                .await;
        }
        let mut args = post_args(&fx, &format!("{}/{SECRET}", fx.api.uri()));
        if quiet {
            args.insert(0, "--quiet".to_string());
        }
        let out = binary(
            args,
            fx.tmp.path().into(),
            vec![("TASKFAST_API_KEY", KEY.to_string())],
        )
        .await;

        assert_ne!(out.status.code(), Some(0));
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(all.contains("fee submit-draft"), "{all}");
        assert!(!all.contains(SECRET), "{all}");

        let submit = submit_of(KEY, &fx.signed().await);
        let mut want = vec![prepare(KEY), submit.clone(), submit];
        for seen in &mut want {
            seen.0 = seen.0.replacen(' ', &format!(" /{SECRET}"), 1);
        }
        assert_eq!(requests(&fx.api).await, want);
    }
}
