// SPDX-License-Identifier: MIT
//! `taskfast post` signs the submission fee transfer and hands it to TaskFast
//! without sending it: the real binary, a JSON-RPC node and an API.

mod common;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use alloy_consensus::{SignableTransaction, Transaction, TxEnvelope};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{keccak256, Address};
use alloy_signer_local::PrivateKeySigner;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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
            "eth_getTransactionReceipt" => json!({"status": "0x1"}),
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

impl Rig {
    async fn new() -> Self {
        Self::with_node(false).await
    }

    async fn with_node(empty_wallet: bool) -> Self {
        let api = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/task_drafts"))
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
        let signer = PrivateKeySigner::random();
        taskfast_agent::keystore::save_signer(&signer, &home.path().join("wallet.json"), "pw")
            .unwrap();
        std::fs::write(home.path().join("pw"), b"pw").unwrap();
        Rig {
            api_base: api.uri(),
            api,
            node,
            home,
            address: format!("{:#x}", signer.address()),
        }
    }

    /// Answer the next submit (and every later one, unless `times` is set).
    async fn on_submit(&self, reply: ResponseTemplate, times: Option<u64>) {
        let mock = Mock::given(method("POST"))
            .and(path(format!("/task_drafts/{DRAFT_ID}/submit")))
            .respond_with(reply);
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
async fn a_refused_post_sends_no_transaction_and_keeps_the_server_refusal() {
    for (status, code) in [
        (422, "new_agent_budget_cap"),
        (409, "new_agent_live_task_limit"),
        (402, "insufficient_wallet_balance"),
    ] {
        let rig = Rig::new().await;
        rig.on_submit(refused(status, code), None).await;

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
        let prepare: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(prepare["poster_wallet_address"], rig.address.as_str());
        assert_eq!(prepare["pickup_deadline_hours"], 24);
        let submit: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(submit.as_object().unwrap().len(), 1, "{submit}");
        assert_eq!(rig.journal(), json!({}), "{code}");
    }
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
    let bytes = hex::decode(raw.trim_start_matches("0x")).unwrap();
    let tx = TxEnvelope::decode_2718(&mut bytes.as_slice()).expect("a signed transaction");
    let TxEnvelope::Legacy(signed) = &tx else {
        panic!("a legacy transaction: {tx:?}")
    };
    let signer = signed
        .signature()
        .recover_address_from_prehash(&signed.tx().signature_hash())
        .unwrap();
    assert_eq!(format!("{signer:#x}"), rig.address);
    assert_eq!(tx.to(), Some(TOKEN.parse::<Address>().unwrap()));
    assert_eq!(tx.input().as_ref(), calldata());
    assert_eq!(tx.chain_id(), Some(42431));
    let data = envelope(&out)["data"].clone();
    assert_eq!(data["draft_id"], DRAFT_ID);
    assert_eq!(data["task_id"], TASK_ID);
    assert_eq!(data["submission_fee_status"], "pending_confirmation");
    assert_eq!(data["submission_fee_tx_hash"], hash_of(raw));
    assert_eq!(rig.sends().await, 0);
    assert_eq!(rig.journal(), json!({}));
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

#[tokio::test]
async fn a_refusal_after_a_lost_answer_does_not_claim_that_nothing_was_paid() {
    for (first, status, code) in [
        (503, 409, "new_agent_live_task_limit"),
        (504, 402, "submission_fee_hash_reused"),
    ] {
        let rig = Rig::new().await;
        rig.on_submit(ResponseTemplate::new(first), Some(1)).await;
        rig.on_submit(refused(status, code), None).await;

        let out = rig.post(&["--no-trace"]).await;

        let raw = rig.signatures().await[0].clone();
        let error = error_of(&out);
        assert_unknown(&error, &hash_of(&raw));
        assert!(message_of(&error).contains(code), "{error}");
        assert_eq!(rig.journal()[DRAFT_KEY], raw.as_str());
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
async fn the_signed_transfer_never_reaches_the_output_or_the_trace() {
    for quiet in [false, true] {
        for (case, reply) in [
            Some(created()),
            Some(refused(422, "new_agent_budget_cap")),
            Some(lost()),
            None,
            None,
        ]
        .into_iter()
        .enumerate()
        {
            let rig = Rig::new().await;
            match reply {
                Some(reply) => rig.on_submit(reply, None).await,
                None => {
                    Mock::given(method("POST"))
                        .and(path(format!("/task_drafts/{DRAFT_ID}/submit")))
                        .respond_with(move |req: &wiremock::Request| {
                            let body: Value = serde_json::from_slice(&req.body).unwrap();
                            let raw = body["signature"].as_str().unwrap();
                            let loud = raw.to_ascii_uppercase();
                            if case == 3 {
                                ResponseTemplate::new(422)
                                    .set_body_json(json!({"error": loud, "message": raw}))
                            } else {
                                ResponseTemplate::new(201).set_body_json(json!({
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
            assert!(!seen.to_ascii_lowercase().contains(needle), "{seen}");
        }
    }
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
    assert!(message.contains("taskfast fee retry"), "{message}");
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
async fn the_wallet_lock_is_held_until_the_submit_has_its_answer() {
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
    assert!(
        fs4::FileExt::try_lock(&lock).is_err(),
        "free during a repeat"
    );
    assert!(child.wait().unwrap().success());
    drop(lock);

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
    for case in ["no entry", "other bytes", "no lock path", "no file"] {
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
            _ => {}
        }
        std::fs::write(rig.journal_path(), journal.to_string()).unwrap();
        if case == "no file" {
            std::fs::remove_file(rig.journal_path()).unwrap();
        }

        let out = rig.run_printed(&command).await;

        assert_eq!(out.status.code(), Some(2), "{case}: {}", text(&out.stdout));
        let message = message_of(&error_of(&out));
        assert!(message.contains("nothing was sent"), "{case}: {message}");
        assert_eq!(rig.signatures().await.len(), 1, "{case}");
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
async fn a_correlation_id_that_echoes_the_signed_transfer_is_dropped() {
    for globals in [&[][..], &["--quiet"]] {
        for echo in [None, Some(false), Some(true)] {
            let rig = Rig::new().await;
            Mock::given(method("POST"))
                .and(path(format!("/task_drafts/{DRAFT_ID}/submit")))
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
            if echo.is_none() {
                assert!(seen.contains("req-normal"), "{seen}");
                if globals.is_empty() {
                    assert!(text(&out.stdout).contains("req-normal"));
                }
            }
            seen += &text(&out.stdout);
            seen += &text(&out.stderr);
            assert!(!seen.to_ascii_lowercase().contains(&needle), "{seen}");
        }
    }
}

#[test]
fn two_replays_on_one_thread_do_not_hang() {
    use taskfast_cli::cmd::fee_draft::{run, FeeCommand, SubmitDraftArgs};

    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let rig = Rig::new().await;
            rig.on_submit(created().set_delay(Duration::from_millis(300)), None)
                .await;
            let raw = format!("0x{}", "f8".repeat(40));
            let keystore = rig.home.path().join("wallet.json");
            rig.seed_journal(
                &json!({
                    DRAFT_KEY: raw,
                    format!("draft-lock:{DRAFT_ID}"): keystore.to_str().unwrap(),
                })
                .to_string(),
            );
            let ctx = taskfast_cli::cmd::Ctx {
                api_key: Some("k".into()),
                environment: taskfast_cli::Environment::Local,
                api_base: Some(rig.api_base.clone()),
                config_path: rig.home.path().join(".taskfast/config.json"),
                allow_custom_endpoints: true,
                quiet: true,
                ..Default::default()
            };
            let replay = || {
                let args = SubmitDraftArgs {
                    draft_id: DRAFT_ID.parse().unwrap(),
                    tx_hash: hash_of(&raw).parse().unwrap(),
                };
                run(&ctx, FeeCommand::SubmitDraft(args))
            };
            let (a, b) = tokio::join!(replay(), replay());
            done.send((
                a.is_ok(),
                b.is_ok(),
                rig.signatures().await == [raw.clone(), raw.clone()],
            ))
            .unwrap();
        });
    });

    let outcome = finished
        .recv_timeout(Duration::from_secs(20))
        .expect("two replays joined on one thread must not hang");
    assert_eq!(outcome, (true, true, true));
}
