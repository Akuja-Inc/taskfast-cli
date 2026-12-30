// SPDX-License-Identifier: MIT
//! Integration test for the CLI JSONL trace writer (gh#85): `emit` appends one
//! redaction-safe line per call to a per-agent file beside the config.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::TcpListener;
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockBuilder, MockServer, Request, ResponseTemplate};

use taskfast_cli::cmd::CmdResult;
use taskfast_cli::{trace, Envelope, Environment};

static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn emit_appends_redaction_safe_jsonl_lines() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("TASKFAST_TRACE_DIR");
    std::env::remove_var("TASKFAST_TRACE");
    std::env::remove_var("TASKFAST_AGENT");

    let tmp = private_tempdir();
    let config_path = tmp.path().join("config.json");

    // Response data deliberately includes secret-looking keys; only the
    // allowlisted ids may reach disk.
    let ok: CmdResult = Ok(Envelope::success(
        Environment::Staging,
        false,
        json!({ "task_id": "task_xyz", "wallet_password": "leak-me", "api_key": "am_live" }),
    ));
    trace::emit(
        &config_path,
        Some("poster-1"),
        "post",
        &ok,
        Some("req-corr-1"),
    );
    trace::emit(&config_path, Some("poster-1"), "post", &ok, None);

    // Read every file in the dir: the two emits normally share one daily file,
    // but if the test straddles a UTC midnight they split across two. The line
    // count and redaction guarantees hold regardless.
    let mut body = String::new();
    for entry in std::fs::read_dir(tmp.path().join("traces")).expect("traces dir created") {
        body.push_str(&std::fs::read_to_string(entry.unwrap().path()).unwrap());
    }

    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2, "two emits => two appended lines");

    let rec: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(rec["op"], "post");
    assert_eq!(rec["agent"], "poster-1");
    assert_eq!(rec["kind"], "cli");
    assert_eq!(rec["task_id"], "task_xyz");
    assert_eq!(rec["ok"], true);
    assert_eq!(rec["exit"], 0);
    assert_eq!(
        rec["corr"], "req-corr-1",
        "caller-supplied corr reaches the trace line (gh#91)"
    );

    let rec2: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert!(rec.get("reason").is_none());
    assert!(rec2.get("reason").is_none());
    assert!(
        rec2.get("corr").is_none(),
        "absent corr is omitted, not null"
    );

    // Redaction: secrets carried in the response data must never be written.
    assert!(!body.contains("wallet_password"), "leaked a flag name");
    assert!(!body.contains("leak-me"), "leaked a secret value");
    assert!(!body.contains("api_key"), "leaked api_key");
    assert!(body.ends_with('\n'), "lines are newline-terminated");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let traces = tmp.path().join("traces");
        assert_eq!(mode(&traces), 0o700);
        for entry in std::fs::read_dir(&traces).unwrap() {
            assert_eq!(mode(&entry.unwrap().path()), 0o600);
        }
    }
}

#[test]
fn trace_dir_override_still_writes_under_a_dev_null_config() {
    let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = private_tempdir();
    let dir = tmp.path().join("custom");
    std::env::set_var("TASKFAST_TRACE_DIR", &dir);
    std::env::remove_var("TASKFAST_TRACE");
    std::env::remove_var("TASKFAST_AGENT");

    let ok: CmdResult = Ok(Envelope::success(Environment::Staging, false, json!({})));
    trace::emit(
        std::path::Path::new("/dev/null"),
        Some("a"),
        "post",
        &ok,
        None,
    );
    std::env::remove_var("TASKFAST_TRACE_DIR");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
}

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";
const SUMMARY: &str = "private submission summary";
const KEY: &str = "test-key";
const CORR: &str = "req1";

async fn run_cli(base: &str, root: &Path, args: &[&str], trace: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_taskfast"));
    command
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("TASKFAST_AGENT", "worker")
        .args(["--env", "local", "--allow-custom-endpoints"])
        .args([
            "--config",
            "config.json",
            "--api-base",
            base,
            "--api-key",
            KEY,
        ])
        .stdin(Stdio::null())
        .args(args);
    if let Some(value) = trace {
        command.env("TASKFAST_TRACE", value);
    }
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
}

fn submit_args() -> [&'static str; 5] {
    ["task", "submit", TASK_ID, "--summary", SUMMARY]
}

fn post_request(segment: &str, body: Value) -> MockBuilder {
    Mock::given(method("POST"))
        .and(path(format!("/tasks/{TASK_ID}/{segment}")))
        .and(|r: &Request| r.url.query().is_none())
        .and(header("x-api-key", KEY))
        .and(header("content-type", "application/json"))
        .and(body_json(body))
}

fn reply(status: u16, body: Value) -> ResponseTemplate {
    ResponseTemplate::new(status)
        .insert_header("x-request-id", CORR)
        .set_body_json(body)
}

async fn submit_reply(
    template: ResponseTemplate,
    flags: &[&str],
    trace: Option<&str>,
) -> (Output, Vec<Value>) {
    let root = private_tempdir();
    let server = MockServer::start().await;
    post_request("submit", json!({"summary": SUMMARY}))
        .and(header("api-version", "1.0.0"))
        .respond_with(template)
        .expect(1)
        .mount(&server)
        .await;
    let args: Vec<_> = submit_args()
        .into_iter()
        .chain(flags.iter().copied())
        .collect();
    let output = run_cli(&server.uri(), root.path(), &args, trace).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    server.verify().await;
    (output, trace_records(root.path()))
}

fn trace_records(root: &Path) -> Vec<Value> {
    let entries = match std::fs::read_dir(root.join("traces")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("read trace directory: {error}"),
    };
    let mut entries: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
    entries.sort_unstable();
    entries
        .into_iter()
        .flat_map(|file| {
            let body = std::fs::read_to_string(file).unwrap();
            assert!(body.ends_with('\n'), "trace must end with a newline");
            body.lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn assert_trace(record: &Value, fields: Value) {
    let mut actual = record.as_object().unwrap().clone();
    let at = actual.remove("at").unwrap();
    assert!(at.as_str().unwrap().parse::<jiff::Timestamp>().is_ok());
    let mut expected = fields.as_object().unwrap().clone();
    expected.insert("agent".into(), json!("worker"));
    expected.insert("kind".into(), json!("cli"));
    assert_eq!(actual, expected);
}

fn assert_output(output: &Output, exit: i32) -> Value {
    assert_eq!(output.status.code(), Some(exit), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn completion_body(success: bool, status: &str, message: &str, results: Value) -> Value {
    json!({
        "success": success, "status": status, "task_id": TASK_ID, "message": message,
        "evaluation": { "passed": success, "criteria_results": results, "evaluated_at": "2026-12-28T00:00:00Z" }
    })
}

#[tokio::test]
async fn submit_trace_preserves_success_and_opt_out() {
    let (output, records) = submit_reply(
        reply(200, completion_body(true, "complete", "done", json!([]))),
        &[],
        None,
    )
    .await;
    assert_eq!(assert_output(&output, 0)["data"]["task_id"], TASK_ID);
    assert_eq!(records.len(), 1);
    assert_trace(
        &records[0],
        json!({
            "op": "task submit", "task_id": TASK_ID, "corr": CORR, "exit": 0, "ok": true
        }),
    );

    let root = private_tempdir();
    let server = MockServer::start().await;
    let args = ["--dry-run", "task", "submit", TASK_ID, "--summary", SUMMARY];
    let output = run_cli(&server.uri(), root.path(), &args, None).await;
    assert_eq!(assert_output(&output, 0)["data"]["action"], "would_submit");
    assert!(server.received_requests().await.unwrap().is_empty());
    let records = trace_records(root.path());
    assert_eq!(records.len(), 1);
    assert_trace(
        &records[0],
        json!({
            "op": "task submit", "task_id": TASK_ID, "exit": 0, "ok": true
        }),
    );

    let fixture = reply(
        422,
        completion_body(false, "in_progress", "fixture", criterion_results()),
    );
    let (traced, _) = submit_reply(fixture.clone(), &[], None).await;
    assert_eq!(
        assert_output(&traced, 7)["error"]["completion"],
        one_failed_check()
    );
    for (flags, env) in [(&["--no-trace"][..], None), (&[][..], Some("0"))] {
        let (output, records) = submit_reply(fixture.clone(), flags, env).await;
        assert_same_output(&traced, &output);
        assert_eq!(records.len(), 0, "{records:?}");
    }
    let (quiet, records) = submit_reply(fixture.clone(), &["--quiet"], None).await;
    let (untraced, _) = submit_reply(fixture, &["--quiet", "--no-trace"], None).await;
    assert_same_output(&quiet, &untraced);
    assert_eq!(quiet.status.code(), Some(7));
    assert!(quiet.stdout.is_empty() && quiet.stderr.is_empty());
    assert_eq!(records.len(), 1);
    assert_trace(&records[0], refusal_fields(Some(&["file_exists"])));
}

fn criterion_results() -> Value {
    json!([{
        "criterion": {
            "description": "private criterion description",
            "check_type": "file_exists",
            "check_expression": "private-file.txt",
            "expected_value": "true",
            "target_artifact_pattern": null
        },
        "passed": false,
        "evidence": "private criterion evidence",
        "error": null
    }])
}

fn one_failed_check() -> Value {
    json!({
        "failed_count": 1, "total_count": 1, "omitted_count": 0,
        "failed_checks": [{
            "description": "private criterion description", "check_type": "file_exists",
            "expected_value": "true", "evidence": "private criterion evidence", "error": null,
            "truncated_fields": []
        }]
    })
}

#[tokio::test]
async fn submit_trace_identifies_completion_refusal() {
    let mut all_passed = criterion_results();
    all_passed[0]["passed"] = json!(true);
    for (message, results, completion, failed_checks) in [
        (
            "fixture",
            json!([]),
            json!({"failed_count": 0, "total_count": 0, "omitted_count": 0, "failed_checks": []}),
            None,
        ),
        (
            "all individual checks passed",
            all_passed,
            json!({"failed_count": 0, "total_count": 1, "omitted_count": 0, "failed_checks": []}),
            None,
        ),
        (
            "different private wording",
            criterion_results(),
            one_failed_check(),
            Some(&["file_exists"][..]),
        ),
    ] {
        let fixture = reply(422, completion_body(false, "in_progress", message, results));
        let (output, records) = submit_reply(fixture.clone(), &[], None).await;
        let envelope = assert_output(&output, 7);
        assert_eq!(
            envelope["error"],
            json!({
                "code": "validation", "message": format!("validation [validation_error]: {message}"),
                "completion": completion
            })
        );
        let (untraced, none) = submit_reply(fixture, &["--no-trace"], None).await;
        assert_same_output(&output, &untraced);
        assert_eq!(none.len(), 0, "{none:?}");
        assert_eq!(records.len(), 1);
        assert_trace(&records[0], refusal_fields(failed_checks));
        assert_eq!(envelope["correlation_id"], records[0]["corr"]);
    }
}

#[tokio::test]
async fn submit_trace_orders_distinct_failures_beyond_stdout_limit() {
    let template = &criterion_results()[0];
    let forward: Vec<_> = ["file_exists"; 10]
        .into_iter()
        .chain(["http_status", "count", "regex", "json_schema"])
        .enumerate()
        .map(|(i, check_type)| {
            let mut result = template.clone();
            result["criterion"]["check_type"] = json!(check_type);
            result["criterion"]["description"] = json!(format!("private check {i}"));
            result
        })
        .collect();
    let reversed: Vec<_> = forward.iter().rev().cloned().collect();
    for (results, visible_indices, visible_types) in [
        (&forward, (0..10).collect::<Vec<_>>(), ["file_exists"; 10]),
        (
            &reversed,
            (4..14).rev().collect(),
            [
                "json_schema",
                "regex",
                "count",
                "http_status",
                "file_exists",
                "file_exists",
                "file_exists",
                "file_exists",
                "file_exists",
                "file_exists",
            ],
        ),
    ] {
        let (output, records) = submit_reply(
            reply(
                422,
                completion_body(false, "in_progress", "fixture", json!(results)),
            ),
            &[],
            None,
        )
        .await;
        let checks: Vec<_> = visible_indices
            .into_iter()
            .zip(visible_types)
            .map(|(i, check_type)| {
                json!({
                    "description": format!("private check {i}"), "check_type": check_type,
                    "expected_value": "true", "evidence": "private criterion evidence",
                    "error": null, "truncated_fields": []
                })
            })
            .collect();
        assert_eq!(
            assert_output(&output, 7)["error"]["completion"],
            json!({
                "failed_count": 14, "total_count": 14, "omitted_count": 4, "failed_checks": checks
            })
        );
        assert_eq!(records.len(), 1);
        assert_trace(
            &records[0],
            refusal_fields(Some(&[
                "json_schema",
                "regex",
                "count",
                "http_status",
                "file_exists",
            ])),
        );
    }
}

fn refusal() -> Value {
    completion_body(false, "in_progress", "fixture", json!([]))
}

fn refusal_fields(failed_checks: Option<&[&str]>) -> Value {
    let mut fields = json!({
        "op": "task submit", "task_id": TASK_ID, "corr": CORR, "exit": 7, "ok": false,
        "error": "validation", "reason": "completion_criteria_not_met"
    });
    if let Some(failed_checks) = failed_checks {
        fields["failed_checks"] = json!(failed_checks);
    }
    fields
}

#[tokio::test]
async fn submit_trace_requires_a_confirmed_refusal() {
    let mut valid = completion_body(false, "in_progress", "fixture", criterion_results());
    valid["evaluation"]["summary"] = json!("private evaluation summary");
    let mut with_extra_fields = valid.clone();
    for pointer in [
        "",
        "/evaluation",
        "/evaluation/criteria_results/0",
        "/evaluation/criteria_results/0/criterion",
    ] {
        with_extra_fields.pointer_mut(pointer).unwrap()["future_field"] = json!({"private": true});
    }
    for body in [valid.clone(), with_extra_fields] {
        let (output, records) = submit_reply(reply(422, body), &[], None).await;
        let envelope = assert_output(&output, 7);
        assert_eq!(envelope["error"]["code"], "validation");
        assert_eq!(envelope["error"]["completion"], one_failed_check());
        assert_eq!(records.len(), 1);
        assert_trace(&records[0], refusal_fields(Some(&["file_exists"])));
    }

    let evaluation = &valid["evaluation"];
    let result = &evaluation["criteria_results"][0];
    let criterion = &result["criterion"];
    let mut responses = vec![
        (
            "validation",
            reply(
                422,
                json!({"error": "validation_error", "message": "fixture"}),
            ),
        ),
        (
            "spoofed code",
            reply(
                422,
                json!({"error": "completion_criteria_not_met", "message": "fixture"}),
            ),
        ),
        ("wrong status code", reply(409, valid.clone())),
        (
            "array body",
            reply(
                422,
                json!([
                    evaluation,
                    valid["message"],
                    valid["status"],
                    valid["success"],
                    valid["task_id"]
                ]),
            ),
        ),
    ];
    for (label, pointer, value) in [
        (
            "array evaluation",
            "/evaluation",
            json!([
                evaluation["criteria_results"],
                evaluation["evaluated_at"],
                evaluation["passed"],
                evaluation["summary"]
            ]),
        ),
        (
            "array result",
            "/evaluation/criteria_results/0",
            json!([
                criterion,
                result["error"],
                result["evidence"],
                result["passed"]
            ]),
        ),
        (
            "array criterion",
            "/evaluation/criteria_results/0/criterion",
            json!([
                criterion["check_expression"],
                criterion["check_type"],
                criterion["description"],
                criterion["expected_value"],
                criterion["target_artifact_pattern"]
            ]),
        ),
        ("numeric message", "/message", json!(0)),
        (
            "non-array criteria_results",
            "/evaluation/criteria_results",
            json!({}),
        ),
        (
            "numeric evidence",
            "/evaluation/criteria_results/0/evidence",
            json!(0),
        ),
        (
            "numeric expected_value",
            "/evaluation/criteria_results/0/criterion/expected_value",
            json!(0),
        ),
        (
            "unknown check_type",
            "/evaluation/criteria_results/0/criterion/check_type",
            json!("unknown"),
        ),
        ("null summary", "/evaluation/summary", Value::Null),
        ("passed", "/evaluation/passed", json!(true)),
        ("null passed", "/evaluation/passed", Value::Null),
        ("string false", "/evaluation/passed", json!("false")),
        ("success", "/success", json!(true)),
        ("wrong status", "/status", json!("under_review")),
        (
            "wrong ID",
            "/task_id",
            json!("00000000-0000-0000-0000-0000000000bb"),
        ),
        ("malformed ID", "/task_id", json!("../private-file.txt")),
    ] {
        let mut body = valid.clone();
        *body.pointer_mut(pointer).unwrap() = value;
        responses.push((label, reply(422, body)));
    }
    for (pointer, required) in [
        (
            "",
            &["success", "task_id", "status", "message", "evaluation"][..],
        ),
        (
            "/evaluation",
            &["passed", "criteria_results", "evaluated_at"][..],
        ),
        (
            "/evaluation/criteria_results/0",
            &["criterion", "passed", "evidence"][..],
        ),
        (
            "/evaluation/criteria_results/0/criterion",
            &[
                "description",
                "check_type",
                "check_expression",
                "expected_value",
            ][..],
        ),
    ] {
        for field in required {
            let mut body = valid.clone();
            body.pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(*field)
                .unwrap();
            responses.push((field, reply(422, body)));
        }
    }
    let mut conflict = valid.clone();
    conflict["error"] = json!("completion_criteria_not_met");
    responses.push(("conflicting envelope", reply(422, conflict)));
    let raw = valid.to_string();
    for (label, body) in [
        (
            "duplicate evaluation passed",
            refusal()
                .to_string()
                .replace("\"passed\":false", "\"passed\":false,\"passed\":false"),
        ),
        (
            "duplicate result evidence",
            raw.replacen(
                "\"evidence\":",
                "\"evidence\":\"duplicate\",\"evidence\":",
                1,
            ),
        ),
        (
            "duplicate criterion description",
            raw.replacen(
                "\"description\":",
                "\"description\":\"duplicate\",\"description\":",
                1,
            ),
        ),
        ("empty body", String::new()),
        ("bad JSON", format!("{raw}{{")),
        (
            "body exceeds cap",
            format!("{raw}{}", " ".repeat(64 * 1024)),
        ),
    ] {
        responses.push((label, raw_reply(422, body)));
    }

    let mut false_refusals = Vec::new();
    for (label, response) in responses {
        let (output, mut records) = submit_reply(response.clone(), &[], None).await;
        let (untraced, _) = submit_reply(response, &["--no-trace"], None).await;
        assert_same_output(&output, &untraced);
        let envelope = assert_output(&output, 7);
        assert_eq!(envelope["error"]["code"], "validation", "{label}");
        assert!(envelope["error"].get("completion").is_none(), "{label}");
        assert_eq!(records.len(), 1, "{label}");
        assert_eq!(envelope["correlation_id"], records[0]["corr"], "{label}");
        if records[0]
            .as_object_mut()
            .unwrap()
            .remove("reason")
            .is_some()
        {
            false_refusals.push(label);
        }
        assert_submit_error(&records[0], 7, "validation", Some(CORR));
    }
    assert_eq!(
        false_refusals.len(),
        0,
        "false refusals: {false_refusals:?}"
    );

    let response = raw_reply(200, "{");
    let (output, records) = submit_reply(response.clone(), &[], None).await;
    let (untraced, _) = submit_reply(response, &["--no-trace"], None).await;
    assert_same_output(&output, &untraced);
    let envelope = assert_output(&output, 6);
    assert_eq!(envelope["error"]["code"], "decode");
    assert!(envelope["error"].get("completion").is_none());
    assert_eq!(records.len(), 1);
    assert_submit_error(&records[0], 6, "decode", Some(CORR));
}

#[tokio::test]
async fn submit_trace_excludes_upload_failures() {
    for (status, exit, error) in [(422, 7, "validation"), (500, 11, "upload_not_completed")] {
        let root = private_tempdir();
        std::fs::write(root.path().join("secret.txt"), b"x").unwrap();
        let server = MockServer::start().await;
        post_request(
            "artifacts/uploads",
            json!({
                "filename": "secret.txt", "content_type": "text/plain", "size_bytes": 1
            }),
        )
        .respond_with(reply(status, refusal()))
        .expect(2)
        .mount(&server)
        .await;
        let mut args = submit_args().to_vec();
        args.extend(["--artifact", "secret.txt"]);
        let output = run_cli(&server.uri(), root.path(), &args, None).await;
        assert_eq!(assert_output(&output, exit)["error"]["code"], error);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        args.push("--no-trace");
        let untraced = run_cli(&server.uri(), root.path(), &args, None).await;
        assert_same_output(&output, &untraced);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        let records = trace_records(root.path());
        assert_eq!(records.len(), 1);
        assert_submit_error(&records[0], exit, error, Some(CORR));
    }
}

#[tokio::test]
async fn submit_trace_does_not_classify_a_lost_reply() {
    let (traced, records) = submit_without_reply(&[]).await;
    let (untraced, none) = submit_without_reply(&["--no-trace"]).await;
    assert_same_output(&traced, &untraced);
    assert_eq!(assert_output(&traced, 6)["error"]["code"], "network");
    assert_eq!(none.len(), 0, "{none:?}");
    assert_eq!(records.len(), 1);
    assert_submit_error(&records[0], 6, "network", None);
}

async fn submit_without_reply(flags: &[&str]) -> (Output, Vec<Value>) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let root = private_tempdir();
    let mut args = submit_args().to_vec();
    args.extend_from_slice(flags);
    let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request_line = String::new();
            socket.read_line(&mut request_line).await.unwrap();
            let mut headers = std::collections::BTreeMap::new();
            loop {
                let mut line = String::new();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let (key, value) = line.split_once(':').unwrap();
                headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
            }
            let mut body = vec![0; headers["content-length"].parse().unwrap()];
            socket.read_exact(&mut body).await.unwrap();
            send.send((request_line, headers, body)).unwrap();
        }
    });
    let output = run_cli(&base, root.path(), &args, None).await;
    let (line, headers, body) = received.try_recv().unwrap();
    assert_eq!(line, format!("POST /tasks/{TASK_ID}/submit HTTP/1.1\r\n"));
    assert_eq!(headers["x-api-key"], KEY);
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"summary": SUMMARY})
    );
    assert!(
        received.try_recv().is_err(),
        "submit must not retry after a lost reply"
    );
    server.abort();
    (output, trace_records(root.path()))
}

#[tokio::test]
async fn submit_trace_uses_only_a_parsed_uuid() {
    let long = "x".repeat(2048);
    let uppercase = TASK_ID.to_ascii_uppercase();
    for (id, flags, malformed_config, traced_id) in [
        ("", &[][..], false, None),
        ("../private-file.txt", &[][..], false, None),
        (long.as_str(), &[][..], false, None),
        (
            uppercase.as_str(),
            &["--artifact", "private-file.txt"][..],
            false,
            Some(TASK_ID),
        ),
        (uppercase.as_str(), &[][..], true, Some(TASK_ID)),
    ] {
        let server = MockServer::start().await;
        let root = private_tempdir();
        if malformed_config {
            std::fs::write(root.path().join("config.json"), "{").unwrap();
        }
        let mut args = ["task", "submit", id, "--summary", SUMMARY].to_vec();
        args.extend_from_slice(flags);
        let output = run_cli(&server.uri(), root.path(), &args, None).await;
        assert_eq!(assert_output(&output, 2)["error"]["code"], "usage");
        args.push("--no-trace");
        let untraced = run_cli(&server.uri(), root.path(), &args, None).await;
        assert_same_output(&output, &untraced);
        assert!(server.received_requests().await.unwrap().is_empty());
        let records = trace_records(root.path());
        assert_eq!(records.len(), 1);
        let mut fields = json!({"op": "task submit", "exit": 2, "ok": false, "error": "usage"});
        if let Some(id) = traced_id {
            fields["task_id"] = json!(id);
        }
        assert_trace(&records[0], fields);
    }
}

#[tokio::test]
async fn submit_trace_exit_eight_means_handed_in() {
    let (output, records) = accepted_then_clock_failure(&[]).await;
    let (untraced, none) = accepted_then_clock_failure(&["--no-trace"]).await;
    let envelope = assert_output(&output, 8);
    assert_eq!(envelope["error"]["code"], "handed_in_clock_not_started");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains("your work IS handed in"));
    assert!(message.contains("Do not submit again"));
    assert_same_output(&output, &untraced);
    assert_eq!(none.len(), 0, "{none:?}");
    assert_eq!(records.len(), 1);
    assert_submit_error(
        &records[0],
        8,
        "handed_in_clock_not_started",
        Some("req-clock"),
    );

    let (quiet, records) = accepted_then_clock_failure(&["--quiet"]).await;
    let (untraced, _) = accepted_then_clock_failure(&["--quiet", "--no-trace"]).await;
    assert_same_output(&quiet, &untraced);
    assert_eq!(quiet.status.code(), Some(8));
    assert!(quiet.stdout.is_empty() && quiet.stderr.is_empty());
    assert_eq!(records.len(), 1);
    assert_submit_error(
        &records[0],
        8,
        "handed_in_clock_not_started",
        Some("req-clock"),
    );
}

async fn accepted_then_clock_failure(flags: &[&str]) -> (Output, Vec<Value>) {
    let server = MockServer::start().await;
    post_request("submit", json!({"summary": SUMMARY}))
        .respond_with(reply(
            200,
            completion_body(true, "under_review", "done", json!([])),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let task_path = format!("/tasks/{TASK_ID}");
    Mock::given(method("GET"))
        .and(path(&task_path))
        .and(header("x-api-key", KEY))
        .and(|r: &Request| r.url.query().is_none() && r.body.is_empty())
        .respond_with(ResponseTemplate::new(503).insert_header("x-request-id", "req-clock"))
        .expect(1)
        .mount(&server)
        .await;
    let mut args = submit_args().to_vec();
    args.extend_from_slice(flags);
    let root = private_tempdir();
    let output = run_cli(&server.uri(), root.path(), &args, None).await;
    let requests = server.received_requests().await.unwrap();
    let paths: Vec<_> = requests.iter().map(|r| r.url.path()).collect();
    assert_eq!(
        paths,
        [format!("{task_path}/submit").as_str(), task_path.as_str()]
    );
    (output, trace_records(root.path()))
}

#[tokio::test]
async fn remedy_trace_keeps_the_original_validation_record() {
    let root = private_tempdir();
    let server = MockServer::start().await;
    let fixture = reply(
        422,
        completion_body(false, "in_progress", "fixture", criterion_results()),
    );
    for segment in ["submit", "remedy"] {
        post_request(segment, json!({"summary": SUMMARY}))
            .and(header("api-version", "1.0.0"))
            .respond_with(fixture.clone())
            .expect(if segment == "submit" { 1 } else { 2 })
            .mount(&server)
            .await;
    }
    let submitted = run_cli(&server.uri(), root.path(), &submit_args(), None).await;
    assert_eq!(
        assert_output(&submitted, 7)["error"]["completion"],
        one_failed_check()
    );
    let mut args = ["task", "remedy", TASK_ID, "--summary", SUMMARY].to_vec();
    let remedy = run_cli(&server.uri(), root.path(), &args, None).await;
    assert_eq!(
        assert_output(&remedy, 7)["error"],
        json!({"code": "validation", "message": "validation [validation_error]: fixture"})
    );
    args.push("--no-trace");
    let untraced = run_cli(&server.uri(), root.path(), &args, None).await;
    assert_same_output(&remedy, &untraced);
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    server.verify().await;
    let records = trace_records(root.path());
    assert_eq!(records.len(), 2);
    assert_trace(&records[0], refusal_fields(Some(&["file_exists"])));
    assert_trace(
        &records[1],
        json!({
            "op": "task remedy", "corr": CORR, "exit": 7, "ok": false, "error": "validation"
        }),
    );
}

fn raw_reply(status: u16, body: impl Into<Vec<u8>>) -> ResponseTemplate {
    ResponseTemplate::new(status)
        .insert_header("x-request-id", CORR)
        .set_body_raw(body, "application/json")
}

fn assert_submit_error(record: &Value, exit: i32, error: &str, corr: Option<&str>) {
    let mut fields = json!({
        "op": "task submit", "task_id": TASK_ID, "exit": exit, "ok": false, "error": error
    });
    if let Some(corr) = corr {
        fields["corr"] = json!(corr);
    }
    assert_trace(record, fields);
}

fn assert_same_output(traced: &Output, untraced: &Output) {
    assert_eq!(traced.status, untraced.status);
    assert_eq!(traced.stdout, untraced.stdout);
    assert_eq!(traced.stderr, untraced.stderr);
}

fn private_tempdir() -> tempfile::TempDir {
    let mut b = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        b.permissions(std::fs::Permissions::from_mode(0o700));
    }
    b.tempdir().unwrap()
}
