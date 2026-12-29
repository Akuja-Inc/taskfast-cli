// SPDX-License-Identifier: MIT
//! `taskfast post` signs the submission fee transfer and hands it to TaskFast
//! without sending it: the real binary, a JSON-RPC node and an API.

mod common;

use std::future::{poll_fn, Future};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::pin::pin;
use std::process::{Command, Output, Stdio};
use std::task::Poll;
use std::time::{Duration, Instant};

use alloy_consensus::{SignableTransaction, Transaction, TxEnvelope};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{keccak256, Address};
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use taskfast_cli::cmd::fee_draft::{run_saved, FeeCommand, SubmitDraftArgs};
use taskfast_cli::cmd::{CmdError, CmdResult, Ctx};
use taskfast_cli::tempo_session::{
    ChainConnection, ChainTarget, Guarded, TempoSession, WalletOpts,
};
use taskfast_cli::Environment;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockBuilder, MockServer, Request, ResponseTemplate};

const DRAFT_ID: &str = "11111111-2222-3333-4444-555555555555";
const DRAFT_KEY: &str = "draft:11111111-2222-3333-4444-555555555555";
const TASK_ID: &str = "99999999-2222-3333-4444-555555555555";
const OTHER_TASK: &str = "00000000-0000-0000-0000-0000000000aa";
const TOKEN: &str = "0x20c0000000000000000000000000000000000000";

struct Node {
    empty_wallet: bool,
}

impl wiremock::Respond for Node {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let result = match body["method"].as_str().unwrap() {
            "eth_chainId" => json!("0xa5bf"),
            "eth_getTransactionCount" => json!("0x0"),
            "eth_gasPrice" => json!("0x1"),
            "eth_estimateGas" if self.empty_wallet => {
                return ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1,
                    "error": {"code": 3, "message": "execution reverted"},
                }));
            }
            "eth_estimateGas" => json!("0x5208"),
            "eth_sendRawTransaction" => {
                json!(hash_of(body["params"][0].as_str().unwrap()))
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

struct Rig {
    api: MockServer,
    node: MockServer,
    api_base: String,
    home: tempfile::TempDir,
    address: String,
}

fn calldata() -> Vec<u8> {
    let mut buf = vec![0xa9, 0x05, 0x9c, 0xbb];
    buf.extend([0u8; 64]);
    buf
}

fn hash_of(raw: &str) -> String {
    let bytes = hex::decode(raw.trim_start_matches("0x")).unwrap();
    format!("{:#x}", keccak256(bytes))
}

fn created() -> ResponseTemplate {
    ResponseTemplate::new(201).set_body_json(json!({
        "id": TASK_ID,
        "status": "open",
        "submission_fee_status": "pending_confirmation",
        "submission_fee_tx_hash": null,
    }))
}

fn refused(status: u16, code: &str) -> ResponseTemplate {
    ResponseTemplate::new(status)
        .set_body_json(json!({"error": code, "message": format!("refused: {code}")}))
}

/// A 5xx that names a wait longer than the retry budget, so it ends the post.
fn lost() -> ResponseTemplate {
    ResponseTemplate::new(504).insert_header("retry-after", "60")
}

fn prepare_body(address: &str) -> Value {
    json!({
        "assignment_type": "open", "budget_max": "1.00", "description": "d",
        "pickup_deadline_hours": 24, "poster_wallet_address": address, "title": "t",
    })
}

fn draft_request(route: &str) -> MockBuilder {
    Mock::given(method("POST"))
        .and(path(route))
        .and(header("x-api-key", "k"))
        .and(header("api-version", "1.0.0"))
        .and(header("accept", "application/json"))
        .and(header("content-type", "application/json"))
        .and(|r: &Request| r.url.query().is_none())
}

fn voucher_from(request: &Request) -> Option<String> {
    let body = request.body_json::<Value>().ok()?;
    let fields = body.as_object()?;
    let voucher = fields.get("signature")?.as_str()?;
    let digits = voucher.strip_prefix("0x")?;
    (fields.len() == 1
        && !digits.is_empty()
        && digits.len().is_multiple_of(2)
        && digits.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| voucher.to_owned())
}

fn submit_request() -> MockBuilder {
    draft_request(&format!("/task_drafts/{DRAFT_ID}/submit"))
        .and(|r: &Request| voucher_from(r).is_some())
}

fn signed_submit_request(address: &str) -> MockBuilder {
    let address = address.to_owned();
    submit_request().and(move |r: &Request| {
        voucher_from(r).is_some_and(|voucher| is_signed_transfer(&voucher, &address))
    })
}

impl Rig {
    async fn new() -> Self {
        Self::with_node(false).await
    }

    async fn with_node(empty_wallet: bool) -> Self {
        let signer = PrivateKeySigner::random();
        let address = format!("{:#x}", signer.address());
        let api = MockServer::start().await;
        draft_request("/task_drafts")
            .and(body_json(prepare_body(&address)))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "draft_id": DRAFT_ID,
                "payload_to_sign": format!("0x{}", hex::encode(calldata())),
                "token_address": TOKEN,
            })))
            .mount(&api)
            .await;
        let node = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(Node { empty_wallet })
            .mount(&node)
            .await;
        let home = common::private_tempdir();
        taskfast_agent::keystore::save_signer(&signer, &home.path().join("wallet.json"), "pw")
            .unwrap();
        std::fs::write(home.path().join("pw"), b"pw").unwrap();
        Rig {
            api_base: api.uri(),
            api,
            node,
            home,
            address,
        }
    }

    /// Answer the next submit (and every later one, unless `times` is set).
    async fn on_submit(&self, reply: ResponseTemplate, times: Option<u64>) {
        let mock = submit_request().respond_with(reply);
        match times {
            Some(n) => mock.up_to_n_times(n).mount(&self.api).await,
            None => mock.mount(&self.api).await,
        }
    }

    fn command(&self, globals: &[&str], args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_taskfast"));
        command
            .current_dir(self.home.path())
            .env_clear()
            .args(["--env", "local", "--allow-custom-endpoints"])
            .args(["--api-base", &self.api_base, "--api-key", "k"])
            .args(globals)
            .args(args)
            .stdin(Stdio::null());
        command
    }

    fn post_command(&self, globals: &[&str]) -> Command {
        let keystore = self.home.path().join("wallet.json");
        let password = self.home.path().join("pw");
        self.command(
            globals,
            &[
                "post",
                "--title",
                "t",
                "--description",
                "d",
                "--budget",
                "1.00",
                "--pickup-deadline-hours",
                "24",
                "--wallet-address",
                &self.address,
                "--keystore",
                keystore.to_str().unwrap(),
                "--wallet-password-file",
                password.to_str().unwrap(),
                "--rpc-url",
                &self.node.uri(),
            ],
        )
    }

    async fn post(&self, globals: &[&str]) -> Output {
        output(self.post_command(globals)).await
    }

    /// Run a printed `taskfast …` command in another shell, as printed. It
    /// names no API base or key, so those come from the environment.
    async fn run_printed(&self, printed: &str) -> Output {
        output(shell(printed, &self.api_base)).await
    }

    /// The `signature` of every submit the API got.
    async fn signatures(&self) -> Vec<String> {
        self.api
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().ends_with("/submit"))
            .map(|r| {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                body["signature"].as_str().unwrap().to_string()
            })
            .collect()
    }

    async fn rpc_methods(&self) -> Vec<String> {
        self.node
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                body["method"].as_str().unwrap().to_string()
            })
            .collect()
    }

    async fn sends(&self) -> usize {
        let methods = self.rpc_methods().await;
        methods
            .iter()
            .filter(|m| *m == "eth_sendRawTransaction")
            .count()
    }

    fn journal_path(&self) -> PathBuf {
        self.home.path().join(".taskfast/fee_retries.json")
    }

    fn journal(&self) -> Value {
        match std::fs::read(self.journal_path()) {
            Ok(raw) => serde_json::from_slice(&raw).unwrap(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(e) => panic!("{e}"),
        }
    }

    fn seed_journal(&self, body: &str) {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let path = self.journal_path();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path.parent().unwrap())
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
    }

    /// Wait until the API got a submit.
    async fn submit_arrived(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.signatures().await.is_empty() {
            assert!(Instant::now() < deadline, "no submit arrived");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// `sh -c <printed>`, with the binary under test as `taskfast`.
fn shell(printed: &str, api_base: &str) -> Command {
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_taskfast"));
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", printed])
        .current_dir("/")
        .env_clear()
        .env("PATH", bin.parent().unwrap())
        .env("TASKFAST_API", api_base)
        .env("TASKFAST_API_KEY", "k")
        .env("TASKFAST_TRACE", "0")
        .stdin(Stdio::null());
    command
}

async fn output(mut command: Command) -> Output {
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn envelope(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "no envelope ({e}): {} {}",
            text(&out.stdout),
            text(&out.stderr)
        )
    })
}

fn error_of(out: &Output) -> Value {
    envelope(out)["error"].clone()
}

fn message_of(error: &Value) -> String {
    error["message"].as_str().unwrap().to_string()
}

/// The `fee submit-draft` command inside a text.
fn printed_command(text: &str) -> String {
    let start = text
        .find("`taskfast fee submit-draft ")
        .unwrap_or_else(|| panic!("no finish command in {text}"));
    let rest = &text[start + 1..];
    rest[..rest.find('`').unwrap()].to_string()
}

/// The payment may or may not have happened, and the text says so.
fn assert_unknown(error: &Value, hash: &str) {
    let message = message_of(error);
    assert_eq!(
        error["partial"]["state"], "voucher_submit_failed",
        "{error}"
    );
    assert_eq!(error["partial"]["signed_tx_hash"], hash, "{error}");
    assert_eq!(error["partial"]["draft_id"], DRAFT_ID, "{error}");
    assert!(
        message.contains("cannot tell if the fee was sent"),
        "{message}"
    );
    assert!(message.contains("task list --kind posted"), "{message}");
    assert!(!message.contains("nothing was paid"), "{message}");
}

#[tokio::test]
async fn a_refused_post_checks_the_full_signed_request_contract() {
    for (status, code) in [
        (422, "new_agent_budget_cap"),
        (409, "new_agent_live_task_limit"),
        (402, "insufficient_wallet_balance"),
    ] {
        let rig = Rig::new().await;
        signed_submit_request(&rig.address)
            .respond_with(refused(status, code))
            .expect(1)
            .mount(&rig.api)
            .await;

        let out = rig.post(&["--no-trace"]).await;

        assert_eq!(rig.sends().await, 0, "{code}: the node got a transaction");
        assert_eq!(out.status.code(), Some(7), "{code}");
        let error = error_of(&out);
        assert_eq!(error["code"], "validation", "{error}");
        let message = message_of(&error);
        assert!(
            message.starts_with(&format!("validation [{code}]: refused: {code}")),
            "{message}"
        );
        assert!(
            message.contains("was not sent and nothing was paid"),
            "{message}"
        );
        assert!(!message.contains("was sent"), "{message}");
        assert!(error.get("partial").is_none_or(Value::is_null), "{error}");
        let requests = rig.api.received_requests().await.unwrap();
        let seen: Vec<_> = requests
            .iter()
            .map(|r| {
                (
                    format!("{} {}", r.method, r.url.path()),
                    r.url.query().map(String::from),
                    r.headers["x-api-key"].to_str().unwrap().to_string(),
                )
            })
            .collect();
        let post = |path: String| (format!("POST {path}"), None, "k".to_string());
        assert_eq!(
            seen,
            [
                post("/task_drafts".into()),
                post(format!("/task_drafts/{DRAFT_ID}/submit")),
            ],
            "{code}"
        );
        for request in &requests {
            assert_eq!(request.headers["accept"], "application/json");
            assert_eq!(request.headers["content-type"], "application/json");
            assert_eq!(request.headers["api-version"], "1.0.0");
        }
        assert_eq!(
            requests[0].body_json::<Value>().unwrap(),
            prepare_body(&rig.address)
        );
        let submit: Value = requests[1].body_json().unwrap();
        assert_eq!(submit.as_object().unwrap().len(), 1);
        let raw = submit["signature"].as_str().unwrap();
        assert_signed_transfer(raw, &rig.address);
        assert_eq!(rig.journal(), json!({}), "{code}");
    }
}

#[tokio::test]
async fn a_refusal_fixture_does_not_answer_requests_that_break_the_contract() {
    let rig = Rig::new().await;
    signed_submit_request(&rig.address)
        .respond_with(refused(422, "new_agent_budget_cap"))
        .expect(0)
        .mount(&rig.api)
        .await;
    let prepare = prepare_body(&rig.address);
    let mut wrong_body = prepare.clone();
    wrong_body["pickup_deadline_hours"] = json!(4);
    let submit = format!("/task_drafts/{DRAFT_ID}/submit");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (route, version, body) in [
        ("/task_drafts", "0.0.0", prepare.clone()),
        ("/task_drafts?extra=1", "1.0.0", prepare),
        ("/task_drafts", "1.0.0", wrong_body),
        (
            submit.as_str(),
            "1.0.0",
            json!({"signature": format!("0x{}", "ab".repeat(32))}),
        ),
    ] {
        let response = client
            .post(format!("{}{route}", rig.api_base))
            .header("x-api-key", "k")
            .header("api-version", version)
            .header("accept", "application/json")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
    }
    assert_eq!(rig.api.received_requests().await.unwrap().len(), 4);
    assert_eq!(rig.rpc_methods().await.len(), 0);
}

#[tokio::test]
async fn a_post_hands_over_the_signed_transfer_and_prints_its_ids() {
    let rig = Rig::new().await;
    rig.on_submit(created(), None).await;

    let out = rig.post(&["--no-trace"]).await;

    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stdout));
    let [raw] = &rig.signatures().await[..] else {
        panic!("one submit")
    };
    assert_signed_transfer(raw, &rig.address);
    let data = envelope(&out)["data"].clone();
    assert_eq!(data["draft_id"], DRAFT_ID);
    assert_eq!(data["task_id"], TASK_ID);
    assert_eq!(data["submission_fee_status"], "pending_confirmation");
    assert_eq!(data["submission_fee_tx_hash"], hash_of(raw));
    assert_eq!(rig.sends().await, 0);
    assert_eq!(rig.journal(), json!({}));
}

fn assert_signed_transfer(raw: &str, address: &str) {
    assert!(
        is_signed_transfer(raw, address),
        "signed voucher did not match the fixture"
    );
}

fn is_signed_transfer(raw: &str, address: &str) -> bool {
    let Some(bytes) = raw.strip_prefix("0x").and_then(|hex| hex::decode(hex).ok()) else {
        return false;
    };
    let mut encoded = bytes.as_slice();
    let Ok(TxEnvelope::Legacy(signed)) = TxEnvelope::decode_2718(&mut encoded) else {
        return false;
    };
    let tx = signed.tx();
    let signer = signed
        .signature()
        .recover_address_from_prehash(&tx.signature_hash());
    encoded.is_empty()
        && signer.is_ok_and(|signer| format!("{signer:#x}") == address)
        && tx.to() == Some(TOKEN.parse::<Address>().unwrap())
        && tx.input().as_ref() == calldata()
        && tx.chain_id() == Some(42431)
        && tx.nonce() == 0
        && tx.value().is_zero()
}

/// Forwards to `upstream`, and closes the first submit without an answer.
fn drop_first_submit_answer(upstream: &str) -> String {
    let upstream = upstream.trim_start_matches("http://").to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            let mut server = TcpStream::connect(&upstream).unwrap();
            let dropped = dropped.clone();
            let mut answers = client.try_clone().unwrap();
            let mut from_server = server.try_clone().unwrap();
            let mute = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let muted = mute.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = from_server.read(&mut buf) {
                    if muted.load(std::sync::atomic::Ordering::SeqCst) {
                        let _ = answers.shutdown(Shutdown::Both);
                        break;
                    }
                    let _ = answers.write_all(&buf[..n]);
                }
            });
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = client.read(&mut buf) {
                    if text(&buf[..n]).contains("/submit ")
                        && !dropped.swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        mute.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    if server.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    url
}

#[tokio::test]
async fn after_a_lost_answer_the_printed_command_sends_the_same_signed_bytes() {
    for (closed, odd) in [(false, false), (true, false), (false, true)] {
        let mut rig = Rig::new().await;
        if closed {
            rig.api_base = drop_first_submit_answer(&rig.api.uri());
            // The dropped submit, then its automatic repeat.
            rig.on_submit(lost(), Some(2)).await;
        } else {
            rig.on_submit(lost(), Some(1)).await;
        }
        rig.on_submit(created(), None).await;

        let state = rig
            .home
            .path()
            .join(if odd { "a dir/it's" } else { ".taskfast" });
        if odd {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&state)
                .unwrap();
        }
        let config = state.join("config.json");
        let journal = || -> Value {
            serde_json::from_slice(&std::fs::read(state.join("fee_retries.json")).unwrap()).unwrap()
        };

        let out = rig
            .post(&["--no-trace", "--config", config.to_str().unwrap()])
            .await;

        assert_eq!(out.status.code(), Some(6), "{}", text(&out.stdout));
        let raw = rig.signatures().await[0].clone();
        let error = error_of(&out);
        assert_unknown(&error, &hash_of(&raw));
        assert_eq!(journal()[DRAFT_KEY], raw.as_str());

        let finished = rig.run_printed(&printed_command(&message_of(&error))).await;

        assert_eq!(
            finished.status.code(),
            Some(0),
            "{}",
            text(&finished.stdout)
        );
        let signatures = rig.signatures().await;
        assert!(signatures.iter().all(|s| *s == raw), "one signature");
        assert_eq!(envelope(&finished)["data"]["task_id"], TASK_ID);
        assert_eq!(
            envelope(&finished)["data"]["submission_fee_tx_hash"],
            hash_of(&raw)
        );
        assert_eq!(journal(), json!({}));
        assert_eq!(rig.sends().await, 0);
    }
}

async fn mount_lost_answer_refusal(rig: &Rig, first: u16, status: u16, code: &str) {
    signed_submit_request(&rig.address)
        .respond_with(ResponseTemplate::new(first))
        .up_to_n_times(1)
        .mount(&rig.api)
        .await;
    signed_submit_request(&rig.address)
        .respond_with(refused(status, code))
        .mount(&rig.api)
        .await;
}

#[tokio::test]
async fn a_lost_answer_refusal_fixture_rejects_a_hash_before_either_reply() {
    let rig = Rig::new().await;
    mount_lost_answer_refusal(&rig, 503, 409, "new_agent_live_task_limit").await;
    let hash = format!("0x{}", "ab".repeat(32));
    let api = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut statuses = Vec::new();
    for _ in 0..2 {
        statuses.push(
            api.post(format!("{}/task_drafts/{DRAFT_ID}/submit", rig.api_base))
                .header("x-api-key", "k")
                .header("api-version", "1.0.0")
                .header("accept", "application/json")
                .json(&json!({"signature": hash}))
                .send()
                .await
                .unwrap()
                .status(),
        );
    }
    assert_eq!(statuses, [reqwest::StatusCode::NOT_FOUND; 2]);
    assert_eq!(rig.api.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_refusal_after_a_lost_answer_does_not_claim_that_nothing_was_paid() {
    for (first, status, code) in [
        (503, 409, "new_agent_live_task_limit"),
        (504, 402, "submission_fee_hash_reused"),
    ] {
        let rig = Rig::new().await;
        mount_lost_answer_refusal(&rig, first, status, code).await;

        let out = rig.post(&["--no-trace"]).await;

        let signatures = rig.signatures().await;
        let [first, second] = &signatures[..] else {
            panic!("expected two submits")
        };
        assert!(first == second, "repeated submit must use identical bytes");
        let requests = rig.api.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].url.path(), "/task_drafts");
        assert_eq!(rig.sends().await, 0);
        let error = error_of(&out);
        assert_unknown(&error, &hash_of(first));
        assert!(message_of(&error).contains(code), "{error}");
        assert!(
            rig.journal()[DRAFT_KEY] == first.as_str(),
            "keep the original voucher"
        );
    }
}

#[tokio::test]
async fn a_fee_claim_conflict_as_first_reply_keeps_the_saved_transfer() {
    for code in ["submission_fee_hash_reused", "retry_in_progress"] {
        let rig = Rig::new().await;
        rig.on_submit(refused(409, code), None).await;

        let out = rig.post(&["--no-trace"]).await;

        let raw = rig.signatures().await[0].clone();
        let error = error_of(&out);
        assert_unknown(&error, &hash_of(&raw));
        let message = message_of(&error);
        assert!(message.contains(code), "{message}");
        assert!(
            message.contains("Do not run `taskfast post` again"),
            "{message}"
        );
        assert_eq!(rig.journal()[DRAFT_KEY], raw.as_str());
    }
}

#[tokio::test]
async fn a_post_killed_during_the_submit_is_finished_with_the_same_signed_bytes() {
    use std::os::unix::fs::PermissionsExt;
    for globals in [&["--no-trace"][..], &["--no-trace", "--quiet"]] {
        let rig = Rig::new().await;
        rig.on_submit(created().set_delay(Duration::from_secs(20)), Some(1))
            .await;
        rig.on_submit(created(), None).await;
        let mut command = rig.post_command(globals);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        rig.submit_arrived().await;
        child.kill().unwrap();
        let out = child.wait_with_output().unwrap();

        assert!(out.stdout.is_empty(), "{}", text(&out.stdout));
        let raw = rig.signatures().await[0].clone();
        assert_eq!(rig.journal()[DRAFT_KEY], raw.as_str());
        let mode = std::fs::metadata(rig.journal_path()).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
        let finished = rig.run_printed(&printed_command(&text(&out.stderr))).await;

        assert_eq!(
            finished.status.code(),
            Some(0),
            "{}",
            text(&finished.stdout)
        );
        assert_eq!(rig.signatures().await, [raw.clone(), raw]);
        assert_eq!(rig.sends().await, 0);
    }
}

#[tokio::test]
async fn a_wrong_type_fee_error_never_exposes_the_signed_payment_in_verbose_output() {
    let rig = Rig::new().await;
    let prefix = "\"retry_after_seconds\":";
    signed_submit_request(&rig.address)
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = req.body_json().unwrap();
            let raw = body["signature"].as_str().unwrap();
            ResponseTemplate::new(422)
                .set_body_raw(format!("{{\n{prefix}\"{raw}\"\n}}"), "application/json")
        })
        .expect(1)
        .mount(&rig.api)
        .await;
    let trace = rig.home.path().join("trace");
    let mut command = rig.post_command(&["--verbose=warn", "--log-format", "json"]);
    command.env("TASKFAST_TRACE_DIR", &trace);

    let out = output(command).await;

    let requests = rig.api.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].url.path(), "/task_drafts");
    let signatures = rig.signatures().await;
    let [raw] = &signatures[..] else {
        panic!("expected exactly one submit")
    };
    let needle = raw[2..].to_ascii_lowercase();
    let stderr = text(&out.stderr);
    let stdout = text(&out.stdout);
    assert!(
        !stderr.to_ascii_lowercase().contains(&needle),
        "stderr exposed the signed voucher"
    );
    assert!(
        !stdout.to_ascii_lowercase().contains(&needle),
        "stdout exposed the signed voucher"
    );
    let files: Vec<_> = std::fs::read_dir(trace)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(!files.is_empty());
    for file in files {
        let trace = std::fs::read_to_string(file.path()).unwrap();
        assert!(
            !trace.to_ascii_lowercase().contains(&needle),
            "trace exposed the signed voucher"
        );
    }
    let warning = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["level"] == "WARN" && event["fields"]["code"] == 422)
        .expect("parse warning");
    assert_eq!(warning["fields"]["kind"], "Data");
    assert_eq!(warning["fields"]["line"], 2);
    assert_eq!(warning["fields"]["column"], prefix.len() + raw.len() + 2);
    assert_eq!(out.status.code(), Some(7));
    assert_unknown(&error_of(&out), &hash_of(raw));
    assert!(
        rig.journal()[DRAFT_KEY] == raw.as_str(),
        "keep the original voucher"
    );
    assert_eq!(rig.sends().await, 0);
}

#[tokio::test]
async fn the_signed_transfer_never_reaches_the_output_or_the_trace() {
    use std::os::unix::fs::PermissionsExt;

    for quiet in [false, true] {
        for (case, reply) in [
            Some(created()),
            Some(refused(422, "new_agent_budget_cap")),
            Some(lost()),
            None,
            None,
            Some(lost()),
        ]
        .into_iter()
        .enumerate()
        {
            let rig = Rig::new().await;
            if case == 5 {
                let state = rig.journal_path().parent().unwrap().to_owned();
                std::fs::create_dir(&state).unwrap();
                std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o777)).unwrap();
            }
            match reply {
                Some(reply) => rig.on_submit(reply, None).await,
                None => {
                    signed_submit_request(&rig.address)
                        .respond_with(move |req: &wiremock::Request| {
                            let body: Value = serde_json::from_slice(&req.body).unwrap();
                            let raw = body["signature"].as_str().unwrap();
                            let loud = raw.to_ascii_uppercase();
                            if case == 3 {
                                ResponseTemplate::new(422)
                                    .insert_header("x-request-id", loud.as_str())
                                    .set_body_json(json!({"error": loud, "message": raw}))
                            } else {
                                ResponseTemplate::new(201)
                                    .insert_header("x-request-id", loud.as_str())
                                    .set_body_json(json!({
                                        "id": TASK_ID,
                                        "status": raw,
                                        "submission_fee_status": loud,
                                    }))
                            }
                        })
                        .mount(&rig.api)
                        .await;
                }
            }
            let trace = rig.home.path().join("trace");
            let mut command = rig.post_command(if quiet { &["--quiet"] } else { &[] });
            command
                .env("TASKFAST_TRACE_DIR", &trace)
                .env("RUST_LOG", "trace");

            let out = output(command).await;

            let raw = rig.signatures().await[0].clone();
            let needle = raw.trim_start_matches("0x");
            let mut seen = text(&out.stdout) + &text(&out.stderr);
            let mut files = 0;
            for entry in std::fs::read_dir(&trace).expect("a trace") {
                seen += &std::fs::read_to_string(entry.unwrap().path()).unwrap();
                files += 1;
            }
            assert!(files > 0);
            assert!(
                !seen.to_ascii_lowercase().contains(needle),
                "output or trace exposed the signed voucher"
            );
            if case == 2 {
                let journal = std::fs::metadata(rig.journal_path()).unwrap();
                assert_eq!(journal.permissions().mode() & 0o777, 0o600);
            } else if case == 5 {
                assert!(!rig.journal_path().exists());
            }
        }
    }
}

#[tokio::test]
async fn a_hash_only_response_cannot_print_or_trace_signed_fee_bytes_as_a_hash() {
    let rig = Rig::new().await;
    rig.on_submit(created(), Some(1)).await;
    let post = rig.post(&["--no-trace"]).await;
    assert!(post.status.success());
    let raw = rig.signatures().await.remove(0);
    assert_signed_transfer(&raw, &rig.address);
    let hash = hash_of(&raw);
    rig.on_submit(
        ResponseTemplate::new(201).set_body_json(json!({
            "id": TASK_ID,
            "status": "blocked_on_submission_fee_debt",
            "bid_order": "medium",
            "submission_fee_status": "pending_confirmation",
            "submission_fee_tx_hash": raw,
        })),
        None,
    )
    .await;
    let trace_dir = rig.home.path().join("trace");
    let mut command = rig.command(
        &["--verbose=warn"],
        &["fee", "submit-draft", DRAFT_ID, "--tx-hash", &hash],
    );
    command.env("TASKFAST_TRACE_DIR", &trace_dir);

    let finished = output(command).await;

    assert!(finished.status.success());
    assert_eq!(rig.api.received_requests().await.unwrap().len(), 3);
    assert_eq!(rig.signatures().await.last(), Some(&hash));
    assert_eq!(rig.sends().await, 0);
    for stream in [&finished.stdout, &finished.stderr] {
        assert!(
            !text(stream).to_ascii_lowercase().contains(&raw[2..]),
            "printed the signed fee"
        );
    }
    let files: Vec<_> = std::fs::read_dir(&trace_dir)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(files.len(), 1);
    let trace = std::fs::read_to_string(files[0].path()).unwrap();
    assert!(
        !trace.to_ascii_lowercase().contains(&raw[2..]),
        "traced the signed fee"
    );
    let record: Value = serde_json::from_str(trace.trim()).unwrap();
    assert_eq!(record["tx_hash"], hash);
    assert_eq!(envelope(&finished)["data"]["submission_fee_tx_hash"], hash);
}

#[tokio::test]
async fn hash_only_recovery_redacts_long_hex_in_all_server_text_without_reading_saved_bytes() {
    let rig = Rig::new().await;
    rig.on_submit(lost(), Some(1)).await;
    let post = rig.post(&["--no-trace"]).await;
    assert_eq!(post.status.code(), Some(6));
    let raw = rig.signatures().await.remove(0);
    let hash = hash_of(&raw);
    let upper = raw[2..].to_ascii_uppercase();
    let journal = std::fs::read(rig.journal_path()).unwrap();
    let lock_path = rig.home.path().join(".taskfast-wallet.lock");
    std::fs::remove_file(&lock_path).unwrap();
    let rpc = rig.rpc_methods().await;
    let cases = [
        (
            "status",
            ResponseTemplate::new(201).set_body_json(json!({
                "id": TASK_ID, "status": format!("invalid-{raw}"), "bid_order": "medium",
                "submission_fee_status": "pending_confirmation", "submission_fee_tx_hash": hash,
            })),
        ),
        (
            "fee-status",
            ResponseTemplate::new(201).set_body_json(json!({
                "id": TASK_ID, "status": "blocked_on_submission_fee_debt", "bid_order": "medium",
                "submission_fee_status": upper, "submission_fee_tx_hash": hash,
            })),
        ),
        (
            "error-message",
            ResponseTemplate::new(422).set_body_json(json!({
                "error": "new_agent_budget_cap", "message": format!("refused: {raw}"),
            })),
        ),
        (
            "error-code",
            ResponseTemplate::new(422).set_body_json(json!({
                "error": format!("bad-{upper}"), "message": "refused",
            })),
        ),
        (
            "normal",
            ResponseTemplate::new(201).set_body_json(json!({
                "id": TASK_ID, "status": "open", "bid_order": "medium",
                "submission_fee_status": null, "submission_fee_tx_hash": hash,
            })),
        ),
    ];
    let mut disclosures = Vec::new();
    let mut responses = Vec::new();
    for (index, (case, response)) in cases.into_iter().enumerate() {
        let corr = if case == "normal" {
            "ordinary-request".into()
        } else {
            format!("echo-{upper}")
        };
        submit_request()
            .and(body_json(json!({"signature": hash})))
            .respond_with(response.insert_header("x-request-id", corr.as_str()))
            .up_to_n_times(1)
            .expect(1)
            .mount(&rig.api)
            .await;
        let trace = rig.home.path().join(format!("trace-{index}"));
        let mut command = rig.command(
            &["--verbose=warn"],
            &["fee", "submit-draft", DRAFT_ID, "--tx-hash", &hash],
        );
        command.env("TASKFAST_TRACE_DIR", &trace);
        let out = output(command).await;
        let files: Vec<_> = std::fs::read_dir(&trace)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(files.len(), 1);
        let line = std::fs::read_to_string(files[0].path()).unwrap();
        for (label, stream) in [
            ("stdout", text(&out.stdout)),
            ("stderr", text(&out.stderr)),
            ("trace", line.clone()),
        ] {
            if stream.to_ascii_lowercase().contains(&raw[2..]) {
                disclosures.push((case, label));
            }
        }
        responses.push((
            case,
            out,
            serde_json::from_str::<Value>(line.trim()).unwrap(),
        ));
    }

    assert!(
        disclosures.is_empty(),
        "signed voucher leaked in {disclosures:?}"
    );
    for (case, out, trace) in responses {
        let data = envelope(&out);
        let corr = if case == "normal" {
            "ordinary-request"
        } else {
            "echo-[redacted]"
        };
        assert_eq!(trace["corr"], corr);
        assert_eq!(data["correlation_id"], corr);
        match case {
            "status" => {
                assert_eq!(data["data"]["status"], "invalid-[redacted]");
                assert_eq!(
                    data["data"]["submission_fee_status"],
                    "pending_confirmation"
                );
            }
            "fee-status" => {
                assert_eq!(data["data"]["status"], "blocked_on_submission_fee_debt");
                assert_eq!(data["data"]["submission_fee_status"], "[redacted]");
            }
            "error-message" | "error-code" => {
                assert_eq!(out.status.code(), Some(7));
                assert_eq!(data["error"]["partial"]["signed_tx_hash"], hash);
                let message = data["error"]["message"].as_str().unwrap();
                assert!(message.contains("[redacted]"));
                let code = if case == "error-message" {
                    "new_agent_budget_cap"
                } else {
                    "bad-[redacted]"
                };
                assert!(message.contains(code));
            }
            _ => assert_eq!(data["data"]["status"], "open"),
        }
        if out.status.success() {
            assert_eq!(data["data"]["submission_fee_tx_hash"], hash);
            assert_eq!(trace["tx_hash"], hash);
        }
    }
    assert_eq!(rig.api.received_requests().await.unwrap().len(), 7);
    let sent = rig.signatures().await;
    assert_eq!(sent.len(), 6);
    assert!(sent[1..].iter().all(|voucher| *voucher == hash));
    assert_eq!(rig.rpc_methods().await, rpc);
    assert!(!lock_path.exists());
    assert!(
        std::fs::read(rig.journal_path()).unwrap() == journal,
        "saved journal changed"
    );
}

#[tokio::test]
async fn without_a_state_directory_a_lost_answer_says_that_the_transfer_is_not_saved() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new().await;
    rig.on_submit(lost(), None).await;

    // A state directory that others can write: nothing is saved in it.
    let state = rig.home.path().join(".taskfast");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o777)).unwrap();

    let out = rig.post(&["--no-trace"]).await;

    let raw = rig.signatures().await[0].clone();
    let error = error_of(&out);
    assert_unknown(&error, &hash_of(&raw));
    let message = message_of(&error);
    assert!(
        message.contains("signed transfer is not saved"),
        "{message}"
    );
    assert!(
        message.contains("`taskfast task get <task_id> --env local --config "),
        "{message}"
    );
    assert!(
        !message.contains("`taskfast task get <task_id>`"),
        "{message}"
    );
    assert!(
        !message.contains("`taskfast fee retry <task_id>`"),
        "{message}"
    );
    assert!(
        message.contains("only if the server confirms that the fee can be replaced"),
        "{message}"
    );
    assert!(!message.contains("--saved-transfer"), "{message}");
    let finished = rig.run_printed(&printed_command(&message)).await;
    assert_eq!(rig.signatures().await.last(), Some(&hash_of(&raw)));
    let shown = text(&finished.stdout) + &text(&finished.stderr);
    assert!(shown.contains("may be paid"), "{shown}");
    assert!(!shown.contains("was sent"), "{shown}");
    assert_eq!(rig.sends().await, 0);
}

#[tokio::test]
async fn a_wallet_that_cannot_pay_the_fee_stops_before_the_submit() {
    let rig = Rig::with_node(true).await;

    let out = rig.post(&["--no-trace"]).await;

    assert_ne!(out.status.code(), Some(0));
    let requests = rig.api.received_requests().await.unwrap();
    let paths: Vec<_> = requests.iter().map(|r| r.url.path()).collect();
    assert_eq!(paths, ["/task_drafts"]);
    assert_eq!(rig.sends().await, 0);
    assert_eq!(rig.journal(), json!({}));
}

#[tokio::test]
async fn only_a_fresh_post_holds_the_wallet_lock_while_waiting_for_submit() {
    let rig = Rig::new().await;
    rig.on_submit(lost(), Some(1)).await;
    let out = rig.post(&["--no-trace"]).await;
    let finish = printed_command(&message_of(&error_of(&out)));
    rig.on_submit(created().set_delay(Duration::from_secs(3)), Some(1))
        .await;
    let mut repeat = shell(&finish, &rig.api_base);
    repeat.stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = repeat.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while rig.signatures().await.len() < 2 {
        assert!(Instant::now() < deadline, "no repeat arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let lock = std::fs::File::open(rig.home.path().join(".taskfast-wallet.lock")).unwrap();
    let unlocked = fs4::FileExt::try_lock(&lock);
    if unlocked.is_ok() {
        fs4::FileExt::unlock(&lock).unwrap();
    }
    assert!(child.wait().unwrap().success());
    let signed = rig.signatures().await;
    assert_eq!(signed.len(), 2);
    assert!(signed[0] == signed[1], "same signed voucher");
    assert_eq!(rig.sends().await, 0);
    assert!(unlocked.is_ok(), "saved replay held the lock during HTTP");

    let rig = Rig::new().await;
    rig.on_submit(created().set_delay(Duration::from_secs(3)), None)
        .await;
    let mut command = rig.post_command(&["--no-trace"]);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    rig.submit_arrived().await;
    let lock = std::fs::File::open(rig.home.path().join(".taskfast-wallet.lock")).unwrap();

    assert!(fs4::FileExt::try_lock(&lock).is_err(), "the lock is free");
    assert!(child.wait().unwrap().success());
    fs4::FileExt::try_lock(&lock).expect("free after the post");
    let signatures = rig.signatures().await;
    assert_eq!(signatures.len(), 1);
    assert_signed_transfer(&signatures[0], &rig.address);
    assert_eq!(rig.sends().await, 0);
}

#[tokio::test]
async fn an_explicit_hash_ignores_matching_incomplete_and_corrupt_journals() {
    for case in ["matching", "incomplete", "corrupt"] {
        let rig = Rig::new().await;
        let raw = format!("0x{}", "f8".repeat(40));
        let hash = hash_of(&raw);
        let mut journal = json!({ DRAFT_KEY: raw });
        if case == "matching" {
            journal[format!("draft-lock:{DRAFT_ID}")] = json!(rig.home.path().join("wallet.json"));
        }
        let before = if case == "corrupt" {
            "not json".into()
        } else {
            journal.to_string()
        };
        rig.seed_journal(&before);
        rig.on_submit(created(), None).await;

        let out = output(rig.command(
            &["--no-trace"],
            &["fee", "submit-draft", DRAFT_ID, "--tx-hash", &hash],
        ))
        .await;

        assert_eq!(out.status.code(), Some(0), "{case}");
        let signatures = rig.signatures().await;
        assert!(
            signatures == std::slice::from_ref(&hash),
            "{case}: expected only the supplied hash"
        );
        assert_eq!(rig.api.received_requests().await.unwrap().len(), 1);
        let data = envelope(&out)["data"].clone();
        assert_eq!(data["draft_id"], DRAFT_ID);
        assert_eq!(data["task_id"], TASK_ID);
        assert_eq!(data["submission_fee_tx_hash"], hash);
        assert_eq!(rig.rpc_methods().await.len(), 0);
        assert!(
            !rig.home.path().join(".taskfast-wallet.lock").exists(),
            "{case}"
        );
        assert!(!text(&out.stderr).contains("cannot be read"), "{case}");
        assert!(
            std::fs::read_to_string(rig.journal_path()).unwrap() == before,
            "{case}"
        );
    }
}

#[tokio::test]
async fn a_hash_that_is_not_the_saved_transfer_is_sent_as_given() {
    let rig = Rig::new().await;
    rig.on_submit(lost(), Some(1)).await;
    rig.on_submit(created(), None).await;
    rig.post(&["--no-trace"]).await;
    let saved = rig.journal();
    let other = format!("0x{}", "ab".repeat(32));

    let out = output(rig.command(
        &["--no-trace"],
        &["fee", "submit-draft", DRAFT_ID, "--tx-hash", &other],
    ))
    .await;

    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stdout));
    assert_eq!(rig.signatures().await.last(), Some(&other));
    assert_eq!(rig.journal(), saved);
}

#[tokio::test]
async fn a_post_leaves_a_saved_fee_retry_in_place() {
    for reply in [created(), refused(422, "new_agent_budget_cap"), lost()] {
        let rig = Rig::new().await;
        let retry = format!("0x{}", "cd".repeat(32));
        rig.seed_journal(&json!({ OTHER_TASK: retry }).to_string());
        rig.on_submit(reply, None).await;

        rig.post(&["--no-trace"]).await;

        assert_eq!(rig.journal()[OTHER_TASK], retry.as_str());
    }
}

#[tokio::test]
async fn a_dry_run_signs_nothing_and_writes_no_file() {
    let rig = Rig::new().await;

    let post = rig.post(&["--no-trace", "--dry-run"]).await;
    let finish = output(rig.command(
        &["--no-trace", "--dry-run"],
        &[
            "fee",
            "submit-draft",
            DRAFT_ID,
            "--tx-hash",
            &format!("0x{}", "ab".repeat(32)),
        ],
    ))
    .await;

    assert_eq!(post.status.code(), Some(0), "{}", text(&post.stdout));
    assert_eq!(finish.status.code(), Some(0), "{}", text(&finish.stdout));
    assert!(!rig.home.path().join(".taskfast").exists());
    assert!(rig.api.received_requests().await.unwrap().is_empty());
    assert_eq!(rig.rpc_methods().await, ["eth_chainId"]);
}

/// Lose one answer, so the post prints the command of a saved transfer.
async fn saved_command(rig: &Rig) -> String {
    rig.on_submit(lost(), Some(1)).await;
    rig.on_submit(created(), None).await;
    let out = rig.post(&["--no-trace"]).await;
    let command = printed_command(&message_of(&error_of(&out)));
    assert!(command.contains("--saved-transfer"), "{command}");
    command
}

#[tokio::test]
async fn an_unreadable_saved_transfer_file_stops_submit_draft_before_any_request() {
    let rig = Rig::new().await;
    let command = saved_command(&rig).await;
    std::fs::write(rig.journal_path(), "not json").unwrap();

    let out = rig.run_printed(&command).await;

    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stdout));
    let message = message_of(&error_of(&out));
    assert!(message.contains("nothing was sent"), "{message}");
    assert!(message.contains("fee_retries.json"), "{message}");
    assert_eq!(rig.signatures().await.len(), 1, "only the post submitted");
    assert_eq!(
        std::fs::read_to_string(rig.journal_path()).unwrap(),
        "not json"
    );
}

#[tokio::test]
async fn a_saved_transfer_command_never_falls_back_to_the_hash() {
    for case in [
        "valid",
        "no entry",
        "other bytes",
        "no lock path",
        "no file",
        "corrupt",
        "unsafe",
        "unavailable lock",
    ] {
        let rig = Rig::new().await;
        let command = saved_command(&rig).await;
        let mut journal = rig.journal();
        match case {
            "no entry" => journal = json!({}),
            "other bytes" => journal[DRAFT_KEY] = json!("0x01"),
            "no lock path" => {
                let map = journal.as_object_mut().unwrap();
                map.retain(|key, _| !key.starts_with("draft-lock:"));
            }
            "unavailable lock" => {
                journal[format!("draft-lock:{DRAFT_ID}")] =
                    json!(rig.home.path().join("missing/wallet.json"));
            }
            _ => {}
        }
        let raw = rig.signatures().await.remove(0);
        let file = rig.journal_path();
        let bytes = if case == "corrupt" {
            json!(raw).to_string()
        } else {
            journal.to_string()
        };
        std::fs::write(&file, &bytes).unwrap();
        if case == "no file" {
            std::fs::remove_file(&file).unwrap();
        } else if case == "unsafe" {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
        }
        let rpc_before = rig.rpc_methods().await;
        let out = rig.run_printed(&command).await;
        assert_eq!(rig.rpc_methods().await, rpc_before, "{case}");
        let signatures = rig.signatures().await;
        if case == "valid" {
            assert!(out.status.success());
            assert!(signatures == [raw.clone(), raw], "one exact replay");
            assert_eq!(rig.journal(), json!({}));
            continue;
        }
        assert_eq!(
            out.status.code(),
            Some(if case == "unavailable lock" { 5 } else { 2 }),
            "{case}"
        );
        let message = message_of(&error_of(&out));
        assert!(
            !message.to_ascii_lowercase().contains(&raw[2..]),
            "{case}: exposed the signed voucher"
        );
        assert!(message.contains("nothing was sent"), "{case}: {message}");
        assert!(message.contains("Do not pay again"), "{case}: {message}");
        assert_eq!(signatures.len(), 1, "{case}");
        assert_eq!(
            rig.api.received_requests().await.unwrap().len(),
            2,
            "{case}"
        );
        if case == "no file" {
            assert!(!file.exists());
        } else {
            assert!(
                std::fs::read_to_string(file).unwrap() == bytes,
                "{case}: journal changed"
            );
        }
    }
}

#[tokio::test]
async fn an_already_paid_hash_submits_with_a_corrupt_fee_journal() {
    let rig = Rig::new().await;
    rig.seed_journal("not json");
    rig.on_submit(created(), None).await;
    let hash = format!("0x{}", "ab".repeat(32));

    let out = output(rig.command(
        &["--no-trace"],
        &["fee", "submit-draft", DRAFT_ID, "--tx-hash", &hash],
    ))
    .await;

    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stdout));
    assert_eq!(rig.signatures().await, [hash]);
}

// Linux only: macOS refuses to create a directory whose name is not UTF-8.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn post_refuses_paths_that_are_not_utf8_before_it_prepares() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let rig = Rig::new().await;
    let odd = rig.home.path().join(OsStr::from_bytes(b"d\xff"));
    std::fs::create_dir(&odd).unwrap();
    let utf8_config = rig.home.path().join(".taskfast/config.json");
    let odd_config = odd.join("config.json");

    for (cwd, config, keystore) in [
        (rig.home.path(), &odd_config, "wallet.json"),
        (odd.as_path(), &utf8_config, "../wallet.json"),
    ] {
        let mut command = rig.post_command(&["--no-trace"]);
        command
            .current_dir(cwd)
            .arg("--config")
            .arg(config)
            .env("TEMPO_KEY_SOURCE", keystore);
        let args: Vec<_> = command.get_args().map(OsStr::to_owned).collect();
        let at = args.iter().position(|a| a == "--keystore").unwrap();
        let mut again = Command::new(env!("CARGO_BIN_EXE_taskfast"));
        again
            .current_dir(cwd)
            .env_clear()
            .env("TEMPO_KEY_SOURCE", keystore)
            .args(args[..at].iter().chain(&args[at + 2..]));

        let out = output(again).await;

        assert_eq!(out.status.code(), Some(2), "{}", text(&out.stdout));
        assert!(message_of(&error_of(&out)).contains("UTF-8"));
    }
    assert!(rig.api.received_requests().await.unwrap().is_empty());
    assert_eq!(rig.rpc_methods().await, Vec::<String>::new());
}

#[tokio::test]
async fn a_correlation_id_that_echoes_the_signed_transfer_is_redacted() {
    for globals in [&[][..], &["--quiet"]] {
        for echo in [None, Some(false), Some(true)] {
            let rig = Rig::new().await;
            signed_submit_request(&rig.address)
                .respond_with(move |req: &wiremock::Request| {
                    let body: Value = serde_json::from_slice(&req.body).unwrap();
                    let raw = body["signature"].as_str().unwrap();
                    let id = match echo {
                        None => "req-normal".to_string(),
                        Some(false) => format!("id-{raw}"),
                        Some(true) => raw[2..].to_ascii_uppercase(),
                    };
                    created().insert_header("x-request-id", id.as_str())
                })
                .mount(&rig.api)
                .await;
            let trace = rig.home.path().join("trace");
            let mut command = rig.post_command(globals);
            command.env("TASKFAST_TRACE_DIR", &trace);

            let out = output(command).await;

            assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
            let needle = rig.signatures().await[0][2..].to_string();
            let mut seen = String::new();
            for entry in std::fs::read_dir(&trace).expect("a trace") {
                seen += &std::fs::read_to_string(entry.unwrap().path()).unwrap();
            }
            let expected = match echo {
                None => "req-normal",
                Some(false) => "id-[redacted]",
                Some(true) => "[redacted]",
            };
            assert!(
                seen.contains(expected),
                "trace lost the sanitized correlation id"
            );
            if globals.is_empty() {
                assert_eq!(envelope(&out)["correlation_id"], expected);
            }
            seen += &text(&out.stdout);
            seen += &text(&out.stderr);
            assert!(
                !seen.to_ascii_lowercase().contains(&needle),
                "output exposed the signed transfer"
            );
        }
    }
}

impl Rig {
    fn saved_context(&self) -> Ctx {
        Ctx {
            api_key: Some("k".into()),
            environment: Environment::Local,
            api_base: Some(self.api_base.clone()),
            config_path: self.home.path().join(".taskfast/config.json"),
            allow_custom_endpoints: true,
            quiet: true,
            ..Default::default()
        }
    }

    fn keystore(&self) -> PathBuf {
        self.home.path().join("wallet.json")
    }

    fn save_fixture(&self) -> String {
        let raw = format!("0x{}", "f8".repeat(40));
        self.seed_journal(
            &json!({
                DRAFT_KEY: raw,
                format!("draft-lock:{DRAFT_ID}"): self.keystore(),
                OTHER_TASK: format!("0x{}", "cd".repeat(32)),
            })
            .to_string(),
        );
        raw
    }

    async fn session(&self, ctx: &Ctx) -> TempoSession {
        let rpc_url = self.node.uri();
        let keystore = self.keystore();
        let password = self.home.path().join("pw");
        ChainConnection::connect(
            ctx,
            &ctx.client().unwrap(),
            Some(&rpc_url),
            ChainTarget::Node,
        )
        .await
        .unwrap()
        .unlock(
            ctx,
            &WalletOpts {
                keystore: keystore.to_str(),
                password_file: Some(&password),
                wallet_address: Some(&self.address),
                rpc_url: Some(&rpc_url),
                receipt_timeout: None,
            },
            "fixture",
        )
        .unwrap()
    }
}

async fn replay_saved(ctx: &Ctx, raw: &str) -> CmdResult {
    run_saved(
        ctx,
        FeeCommand::SubmitDraft(SubmitDraftArgs {
            draft_id: DRAFT_ID.parse().unwrap(),
            tx_hash: hash_of(raw).parse().unwrap(),
        }),
    )
    .await
}

async fn poll_pending<T>(mut future: std::pin::Pin<&mut impl Future<Output = T>>) {
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

fn on_one_thread(test: impl Future<Output = ()> + Send + 'static) {
    let (done, finished) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(test);
        done.send(()).unwrap();
    });
    match finished.recv_timeout(Duration::from_secs(40)) {
        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => thread.join().unwrap(),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("wallet operations blocked the single runtime thread")
        }
    }
}

async fn saved_replay_overlaps_send(guarded: bool, replay_first: bool, refuse: bool) {
    let rig = Rig::new().await;
    let raw = rig.save_fixture();
    let ctx = rig.saved_context();
    let session = rig.session(&ctx).await;
    Mock::given(method("POST"))
        .and(|req: &wiremock::Request| {
            req.body_json::<Value>().unwrap()["method"] == "eth_sendRawTransaction"
        })
        .respond_with(|req: &wiremock::Request| {
            wiremock::Respond::respond(
                &Node {
                    empty_wallet: false,
                },
                req,
            )
            .set_delay(Duration::from_millis(600))
        })
        .with_priority(1)
        .mount(&rig.node)
        .await;
    rig.on_submit(created().set_delay(Duration::from_secs(3)), None)
        .await;
    let guard_ran = tokio::sync::Notify::new();
    let mut replay = pin!(replay_saved(&ctx, &raw));
    let mut send = pin!(async {
        let target = TOKEN.parse().unwrap();
        if guarded {
            let result = session
                .send_transaction_and_wait_guarded(
                    target,
                    calldata().into(),
                    "fixture",
                    None,
                    || async {
                        let lock =
                            std::fs::File::open(rig.home.path().join(".taskfast-wallet.lock"))
                                .unwrap();
                        assert!(
                            fs4::FileExt::try_lock(&lock).is_err(),
                            "guard must run under the wallet lock"
                        );
                        guard_ran.notify_one();
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        if refuse {
                            Err(CmdError::Usage("guard refused".into()))
                        } else {
                            Ok(())
                        }
                    },
                )
                .await;
            if refuse {
                assert!(
                    matches!(result, Err(Guarded::Refused(CmdError::Usage(m))) if m == "guard refused")
                );
                Err(())
            } else {
                result.map_err(|_| ())
            }
        } else {
            session
                .send_transaction(target, calldata().into())
                .await
                .map_err(|_| ())
        }
    });
    let (replayed, sent) = if replay_first {
        tokio::select! {
            _ = &mut replay => panic!("replay must be awaiting its HTTP answer"),
            () = rig.submit_arrived() => {}
        }
        let sent = tokio::select! {
            result = &mut send => result,
            _ = &mut replay => panic!("normal send must finish before the delayed replay reply"),
        };
        (replay.await, sent)
    } else {
        tokio::select! {
            _ = &mut send => panic!("send must be awaiting its HTTP answer or its guard"),
            () = async {
                if guarded {
                    guard_ran.notified().await;
                } else {
                    while rig.sends().await == 0 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            } => {}
        }
        poll_pending(replay.as_mut()).await;
        tokio::join!(replay, send)
    };
    assert!(replayed.is_ok());
    assert_eq!(sent.is_err(), refuse);
    assert_eq!(rig.sends().await, usize::from(!refuse));
    assert!(
        rig.signatures().await == std::slice::from_ref(&raw),
        "one saved voucher"
    );
    assert_eq!(rig.api.received_requests().await.unwrap().len(), 1);
}

#[test]
fn a_saved_replay_and_a_normal_send_finish_on_one_runtime_thread() {
    on_one_thread(async {
        for replay_first in [false, true] {
            saved_replay_overlaps_send(false, replay_first, false).await;
        }
    });
}

#[test]
fn a_guarded_send_and_a_saved_replay_finish_without_weakening_the_guard() {
    on_one_thread(async {
        for (replay_first, refuse) in [(false, false), (true, false), (false, true)] {
            saved_replay_overlaps_send(true, replay_first, refuse).await;
        }
    });
}

#[tokio::test]
async fn a_waiting_saved_replay_rechecks_the_entry_before_submitting() {
    for case in [
        "unchanged",
        "missing",
        "new bytes",
        "new path",
        "unreadable",
    ] {
        let rig = Rig::new().await;
        let raw = rig.save_fixture();
        let ctx = rig.saved_context();
        let mut journal = rig.journal();
        rig.on_submit(created(), None).await;
        let lock_path = rig.home.path().join(".taskfast-wallet.lock");
        let lock = std::fs::File::create_new(lock_path).unwrap();
        fs4::FileExt::lock(&lock).unwrap();
        let mut replay = pin!(replay_saved(&ctx, &raw));
        poll_pending(replay.as_mut()).await;
        assert!(rig.api.received_requests().await.unwrap().is_empty());

        match case {
            "missing" => {
                journal.as_object_mut().unwrap().remove(DRAFT_KEY);
            }
            "new bytes" => journal[DRAFT_KEY] = json!("0x01"),
            "new path" => {
                journal[format!("draft-lock:{DRAFT_ID}")] =
                    json!(rig.home.path().join("second.json"))
            }
            _ => {}
        }
        let expected = if case == "unreadable" {
            "not json".into()
        } else {
            journal.to_string()
        };
        std::fs::write(rig.journal_path(), &expected).unwrap();
        drop(lock);
        let result = replay.await;

        assert_eq!(rig.rpc_methods().await.len(), 0);
        if case == "unchanged" {
            assert!(result.is_ok());
            assert!(
                rig.signatures().await == std::slice::from_ref(&raw),
                "send the original voucher once"
            );
            assert_eq!(rig.api.received_requests().await.unwrap().len(), 1);
        } else {
            assert_eq!(
                result.err().map(|e| e.exit_code().as_u8()),
                Some(2),
                "{case}: replay must refuse"
            );
            assert!(
                rig.api.received_requests().await.unwrap().is_empty(),
                "{case}"
            );
            assert!(
                std::fs::read_to_string(rig.journal_path()).unwrap() == expected,
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn a_replay_answer_does_not_clear_a_newer_saved_entry() {
    for case in ["unchanged", "new bytes", "new path"] {
        let rig = Rig::new().await;
        let raw = rig.save_fixture();
        let ctx = rig.saved_context();
        let mut journal = rig.journal();
        rig.on_submit(created().set_delay(Duration::from_millis(500)), None)
            .await;
        let mut replay = pin!(replay_saved(&ctx, &raw));
        tokio::select! {
            _ = &mut replay => panic!("replay finished before the update"),
            () = rig.submit_arrived() => {}
        }
        match case {
            "new bytes" => journal[DRAFT_KEY] = json!("0x01"),
            "new path" => {
                journal[format!("draft-lock:{DRAFT_ID}")] =
                    json!(rig.home.path().join("second.json"))
            }
            _ => {}
        }
        std::fs::write(rig.journal_path(), journal.to_string()).unwrap();

        assert!(replay.await.is_ok());

        if case == "unchanged" {
            let map = journal.as_object_mut().unwrap();
            map.remove(DRAFT_KEY);
            map.remove(&format!("draft-lock:{DRAFT_ID}"));
        }
        assert!(
            rig.journal() == journal,
            "{case}: preserve every other entry"
        );
        assert!(
            rig.signatures().await == std::slice::from_ref(&raw),
            "send the original voucher once"
        );
        assert_eq!(rig.api.received_requests().await.unwrap().len(), 1);
        assert_eq!(rig.rpc_methods().await.len(), 0);
    }
}

#[tokio::test]
async fn overlapping_saved_replays_can_only_submit_the_same_draft_and_bytes() {
    for (success_first, transient) in [
        (None, false),
        (None, true),
        (Some(false), false),
        (Some(true), false),
    ] {
        let rig = Rig::new().await;
        let raw = rig.save_fixture();
        let ctx = rig.saved_context();
        let conflict = refused(409, "retry_in_progress");
        if transient {
            rig.on_submit(ResponseTemplate::new(503), Some(1)).await;
        }
        let (first, second) = if success_first == Some(true) {
            (created(), conflict)
        } else {
            (conflict, created())
        };
        rig.on_submit(first.set_delay(Duration::from_millis(500)), Some(1))
            .await;
        if success_first.is_some() {
            rig.on_submit(second.set_delay(Duration::from_millis(800)), Some(1))
                .await;
        }

        let mut a = pin!(replay_saved(&ctx, &raw));
        tokio::select! {
            _ = &mut a => panic!("first replay finished before overlap"),
            () = rig.submit_arrived() => {}
        }
        let other = if success_first.is_some() {
            let mut b = pin!(replay_saved(&ctx, &raw));
            tokio::select! {
                _ = &mut a => panic!("first replay finished before the second request"),
                _ = &mut b => panic!("second replay finished before both requests arrived"),
                () = async {
                    while rig.signatures().await.len() < 2 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => {}
            }
            let first = a.await;
            assert_eq!(first.is_ok(), success_first == Some(true));
            if let Err(error) = first {
                assert!(
                    rig.journal()[DRAFT_KEY] == raw.as_str(),
                    "a conflict keeps the voucher"
                );
                assert_unknown_replay(error, &raw);
            }
            b.await
        } else {
            a.await
        };
        if success_first == Some(false) {
            assert!(other.is_ok());
        } else {
            assert_unknown_replay(other.err().unwrap(), &raw);
        }
        let expected = if success_first.is_some() || transient {
            2
        } else {
            1
        };
        let seen = rig.signatures().await;
        assert_eq!(seen.len(), expected);
        assert!(seen.iter().all(|s| *s == raw), "same bytes on all submits");
        if success_first.is_some() {
            assert_eq!(
                replay_saved(&ctx, &raw)
                    .await
                    .err()
                    .map(|e| e.exit_code().as_u8()),
                Some(2)
            );
        } else {
            assert!(
                rig.journal()[DRAFT_KEY] == raw.as_str(),
                "a conflict keeps the voucher"
            );
        }
        assert_eq!(rig.api.received_requests().await.unwrap().len(), expected);
        assert_eq!(rig.rpc_methods().await.len(), 0);
    }
}

fn assert_unknown_replay(error: CmdError, raw: &str) {
    let recovery = error.recovery().unwrap();
    assert_eq!(recovery.signed_tx_hash, hash_of(raw));
    assert!(recovery.text.contains("Do not run `taskfast post` again"));
    assert!(!recovery.text.contains("a fresh `taskfast post` safe"));
}
