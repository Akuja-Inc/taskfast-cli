// SPDX-License-Identifier: MIT
#![doc = "`taskfast bid escrow-quote`, driven through the real binary with an empty"]
#![doc = "environment and no wallet. The rule is the server's section on reading the"]
#![doc = "escrow terms in TaskFast `docs/agent-integration-guide.md`."]

mod common;

use std::path::Path;

use serde_json::{json, Value};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const BID_ID: &str = "2c9e0a44-1f6b-4f0a-8a57-5e2d3b1c9a77";
const KEY: &str = "tk_test_quote";

fn quote(amount: &str) -> Value {
    json!({
        "task_id": "7b0f6c1e-4a52-4f3e-9d2b-0d7c6a9e1f10",
        "bid_id": BID_ID,
        "poster_address": "0x1234567890123456789012345678901234567890",
        "token_address": "0x20c0000000000000000000000000000000000001",
        "chain_id": 42431,
        "decimals": 6,
        "deposit_base": amount,
        "total_debit_base": amount
    })
}

async fn serve(status: u16, body: &Value) -> MockServer {
    let api = MockServer::start().await;
    reply(&api, status, body).await;
    api
}

async fn reply(api: &MockServer, status: u16, body: &Value) {
    reply_raw(api, status, &body.to_string()).await;
}

async fn reply_raw(api: &MockServer, status: u16, body: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/bids/{BID_ID}/escrow/quote")))
        .and(header("x-api-key", KEY))
        .and(|r: &Request| r.url.query().is_none() && r.body.is_empty())
        .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
        .mount(api)
        .await;
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn envelope(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("{e}: {} {}", self.stdout, self.stderr))
    }
}

async fn taskfast(dir: &Path, api: &MockServer, key: Option<&str>, args: &[&str]) -> Ran {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_taskfast"));
    command
        .current_dir(dir)
        .env_clear()
        .args(["--env", "local", "--api-base", &api.uri(), "--no-trace"])
        .args(args);
    if let Some(key) = key {
        command.env("TASKFAST_API_KEY", key);
    }
    let out = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    let ran = Ran {
        code: out.status.code(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    };
    if let Some(key) = key {
        for part in key.lines().filter(|p| !p.trim().is_empty()) {
            assert!(!ran.stdout.contains(part), "key in stdout");
            assert!(!ran.stderr.contains(part), "key in stderr");
        }
    }
    ran
}

async fn read_quote(dir: &Path, api: &MockServer) -> Ran {
    taskfast(dir, api, Some(KEY), &["bid", "escrow-quote", BID_ID]).await
}

fn assert_refused(ran: &Ran, exit: i32, code: &str) {
    assert_eq!(ran.code, Some(exit), "{} {}", ran.stdout, ran.stderr);
    let envelope = ran.envelope();
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert_eq!(envelope["error"]["code"], code, "{envelope}");
    assert!(envelope.get("data").is_none(), "{envelope}");
}

fn write_config(dir: &Path, config: &Value) {
    std::fs::create_dir_all(dir.join(".taskfast")).unwrap();
    std::fs::write(dir.join(".taskfast/config.json"), config.to_string()).unwrap();
}

async fn assert_quote_gets(api: &MockServer, count: usize) {
    let received = api.received_requests().await.unwrap();
    assert_eq!(received.len(), count, "{received:?}");
    for r in &received {
        assert_eq!(r.method.as_str(), "GET");
        assert_eq!(r.url.path(), format!("/bids/{BID_ID}/escrow/quote"));
        assert_eq!(r.url.query(), None);
        assert_eq!(r.headers.get("x-api-key").unwrap(), KEY);
        assert_eq!(r.body, b"");
    }
}

#[tokio::test]
async fn poster_reads_exact_escrow_quote_without_wallet() {
    let dir = common::private_tempdir();
    let api = serve(200, &quote("9007199254740993")).await;
    let ran = taskfast(
        dir.path(),
        &api,
        Some(KEY),
        &["bid", "escrow-quote", BID_ID],
    )
    .await;
    assert_eq!(ran.code, Some(0), "{} {}", ran.stdout, ran.stderr);
    assert_eq!(
        ran.envelope(),
        json!({
            "ok": true,
            "environment": "local",
            "dry_run": false,
            "data": quote("9007199254740993"),
            "security_warnings": []
        })
    );
    assert_quote_gets(&api, 1).await;
}

#[tokio::test]
async fn quote_missing_key_sends_nothing() {
    let dir = common::private_tempdir();
    write_config(dir.path(), &json!({}));
    let api = serve(200, &quote("9007199254740993")).await;
    let ran = taskfast(dir.path(), &api, None, &["bid", "escrow-quote", BID_ID]).await;
    assert_refused(&ran, 2, "missing_api_key");
    assert_quote_gets(&api, 0).await;
}

#[tokio::test]
async fn quote_unusable_key_sends_nothing() {
    let api = serve(200, &quote("9007199254740993")).await;
    for blank in ["", "   "] {
        let dir = common::private_tempdir();
        write_config(dir.path(), &json!({ "api_key": blank }));
        let ran = taskfast(dir.path(), &api, None, &["bid", "escrow-quote", BID_ID]).await;
        assert_refused(&ran, 2, "missing_api_key");
    }
    let dir = common::private_tempdir();
    let ran = taskfast(
        dir.path(),
        &api,
        Some("tk_test\nquote_secret"),
        &["bid", "escrow-quote", BID_ID],
    )
    .await;
    assert_refused(&ran, 3, "auth");
    assert_quote_gets(&api, 0).await;
}

#[tokio::test]
async fn quote_denied_is_auth_without_data() {
    for (status, error) in [
        (401, "unauthorized"),
        (403, "forbidden"),
        (403, "claim_required"),
    ] {
        let dir = common::private_tempdir();
        let api = serve(status, &json!({ "error": error, "message": "Refused." })).await;
        let ran = read_quote(dir.path(), &api).await;
        assert_refused(&ran, 3, "auth");
        assert_quote_gets(&api, 1).await;
    }
}

#[tokio::test]
async fn quote_refusal_never_reuses_terms() {
    let dir = common::private_tempdir();
    let api = serve(200, &quote("9007199254740993")).await;
    assert_eq!(read_quote(dir.path(), &api).await.code, Some(0));
    assert_quote_gets(&api, 1).await;
    for (status, error, message) in [
        (404, "not_found", "Bid not found."),
        (
            409,
            "escrow_quote_unavailable",
            "Escrow terms are not available for this bid right now.",
        ),
    ] {
        api.reset().await;
        reply(&api, status, &json!({ "error": error, "message": message })).await;
        let ran = read_quote(dir.path(), &api).await;
        assert_refused(&ran, 7, "validation");
        let shown = ran.envelope()["error"]["message"].to_string();
        assert!(shown.contains(error), "{shown}");
        assert_quote_gets(&api, 1).await;
    }
}

#[tokio::test]
async fn quote_invalid_bid_id_is_usage() {
    let dir = common::private_tempdir();
    let api = serve(200, &quote("9007199254740993")).await;
    let args = ["bid", "escrow-quote", "not-a-uuid"];
    let ran = taskfast(dir.path(), &api, Some(KEY), &args).await;
    assert_refused(&ran, 2, "usage");
    assert_quote_gets(&api, 0).await;
}

#[tokio::test]
async fn quote_requires_complete_decimal_string_terms() {
    let valid = quote("8000001");
    let mut malformed = Vec::new();
    for field in valid.as_object().unwrap().keys() {
        let mut body = valid.clone();
        body.as_object_mut().unwrap().remove(field);
        malformed.push(body);
    }
    assert_eq!(malformed.len(), 8);
    for field in ["deposit_base", "total_debit_base"] {
        for amount in [json!(8_000_001), json!(""), json!("8.000001")] {
            let mut body = valid.clone();
            body[field] = amount;
            malformed.push(body);
        }
    }
    for body in malformed {
        let dir = common::private_tempdir();
        let api = serve(200, &body).await;
        let ran = read_quote(dir.path(), &api).await;
        assert_refused(&ran, 6, "decode");
        assert_quote_gets(&api, 1).await;
    }
}

#[tokio::test]
async fn quote_requires_wallet_and_token_addresses() {
    let dir = common::private_tempdir();
    let mut valid = quote("8000001");
    valid["poster_address"] = json!("0xabcdef7890123456789012345678901234567890");
    valid["token_address"] = json!("0x20c000000000000000000000000000000000000f");
    let api = serve(200, &valid).await;
    let control = read_quote(dir.path(), &api).await;
    assert_eq!(control.code, Some(0), "{}", control.stdout);
    assert_eq!(control.envelope()["data"], valid);
    assert_quote_gets(&api, 1).await;
    for field in ["poster_address", "token_address"] {
        for address in [
            "",
            "0x",
            "1234567890123456789012345678901234567890",
            "0x123456789012345678901234567890123456789",
            "0x12345678901234567890123456789012345678901",
            "0x123456789012345678901234567890123456789g",
            " 0x1234567890123456789012345678901234567890",
            "0x1234567890123456789012345678901234567890\n",
            "0xAbcdef7890123456789012345678901234567890",
            "0x20c000000000000000000000000000000000000F",
            "0X1234567890123456789012345678901234567890",
        ] {
            let mut body = valid.clone();
            body[field] = json!(address);
            let api = serve(200, &body).await;
            let ran = read_quote(dir.path(), &api).await;
            assert_refused(&ran, 6, "decode");
            assert_quote_gets(&api, 1).await;
        }
    }
}

#[tokio::test]
async fn quote_requires_hyphenated_ids() {
    let dir = common::private_tempdir();
    let valid = quote("8000001");
    for field in ["task_id", "bid_id"] {
        let id = valid[field].as_str().unwrap();
        for other in [
            id.replace('-', ""),
            format!("{{{id}}}"),
            format!("urn:uuid:{id}"),
        ] {
            let mut body = valid.clone();
            body[field] = json!(other);
            let api = serve(200, &body).await;
            let ran = read_quote(dir.path(), &api).await;
            assert_refused(&ran, 6, "decode");
            assert_quote_gets(&api, 1).await;
        }
    }
}

#[tokio::test]
async fn quote_rejects_another_bid() {
    let dir = common::private_tempdir();
    let mut body = quote("9007199254740993");
    body["bid_id"] = json!("2c9e0a44-1f6b-4f0a-8a57-5e2d3b1c9a78");
    let api = serve(200, &body).await;
    let ran = read_quote(dir.path(), &api).await;
    assert_refused(&ran, 6, "decode");
    assert_quote_gets(&api, 1).await;
}

#[tokio::test]
async fn quote_dry_run_still_reads_snapshot() {
    let dir = common::private_tempdir();
    let api = serve(200, &quote("8000001")).await;
    let control = read_quote(dir.path(), &api).await;
    assert_eq!(control.code, Some(0), "{}", control.stdout);
    let mut expected = control.envelope();
    assert_eq!(expected["data"], quote("8000001"));
    assert_eq!(expected["dry_run"], false);
    assert_quote_gets(&api, 1).await;

    let args = ["--dry-run", "bid", "escrow-quote", BID_ID];
    let dry = taskfast(dir.path(), &api, Some(KEY), &args).await;
    assert_eq!(dry.code, Some(0), "{}", dry.stdout);
    expected["dry_run"] = json!(true);
    assert_eq!(dry.envelope(), expected);
    assert_quote_gets(&api, 2).await;
}

#[tokio::test]
async fn bid_help_preserves_existing_verbs_and_quote() {
    let dir = common::private_tempdir();
    let api = serve(200, &quote("9007199254740993")).await;
    let mut shown = Vec::new();
    for args in [
        &["bid", "--help"][..],
        &["bid", "accept", "--help"],
        &["bid", "sample", "download", "--help"],
        &["bid", "escrow-quote", "--help"],
    ] {
        let ran = taskfast(dir.path(), &api, None, args).await;
        assert_eq!(ran.code, Some(0), "{args:?} {}", ran.stderr);
        shown.push(ran.stdout);
    }
    let mut verbs: Vec<&str> = shown[0]
        .lines()
        .skip_while(|l| *l != "Commands:")
        .skip(1)
        .take_while(|l| !l.is_empty())
        .filter(|l| l.starts_with("  ") && !l.starts_with("   "))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    verbs.sort_unstable();
    assert_eq!(
        verbs,
        [
            "accept",
            "cancel",
            "create",
            "escrow-quote",
            "help",
            "list",
            "reject",
            "sample"
        ]
    );
    assert!(shown[1].contains("bid accept"), "{}", shown[1]);
    assert!(shown[2].contains("bid sample download"), "{}", shown[2]);
    assert!(shown[3].contains("<BID_ID>"), "{}", shown[3]);
    assert_quote_gets(&api, 0).await;
}

#[tokio::test]
async fn quote_refuses_array_body() {
    let valid = quote("8000001");
    let in_field_order = |names: [&str; 8]| Value::from(names.map(|n| valid[n].clone()).to_vec());
    let honest = in_field_order([
        "task_id",
        "bid_id",
        "poster_address",
        "token_address",
        "chain_id",
        "decimals",
        "deposit_base",
        "total_debit_base",
    ]);
    let swapped = in_field_order([
        "task_id",
        "bid_id",
        "token_address",
        "poster_address",
        "chain_id",
        "decimals",
        "deposit_base",
        "total_debit_base",
    ]);
    for body in [
        honest.to_string(),
        swapped.to_string(),
        format!(" \t\r\n{honest}"),
    ] {
        let dir = common::private_tempdir();
        let api = MockServer::start().await;
        reply_raw(&api, 200, &body).await;
        let ran = read_quote(dir.path(), &api).await;
        assert_refused(&ran, 6, "decode");
        assert_quote_gets(&api, 1).await;
    }
}

#[tokio::test]
async fn quote_accepts_object_body_after_json_whitespace() {
    let dir = common::private_tempdir();
    let api = MockServer::start().await;
    reply_raw(&api, 200, &format!(" \t\r\n{}\n", quote("8000001"))).await;
    let ran = read_quote(dir.path(), &api).await;
    assert_eq!(ran.code, Some(0), "{} {}", ran.stdout, ran.stderr);
    assert_eq!(ran.envelope()["data"], quote("8000001"));
    assert_quote_gets(&api, 1).await;
}
