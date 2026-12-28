// SPDX-License-Identifier: MIT
//! Integration test for the CLI JSONL trace writer (gh#85): `emit` appends one
//! redaction-safe line per call to a per-agent file beside the config.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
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
}

#[tokio::test]
async fn submit_trace_identifies_completion_refusal() {
    let criterion_results = json!([{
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
    }]);
    for (message, results) in [
        ("fixture", json!([])),
        ("different private wording", criterion_results),
    ] {
        let fixture = reply(422, completion_body(false, "in_progress", message, results));
        let (output, records) = submit_reply(fixture.clone(), &[], None).await;
        assert_eq!(
            assert_output(&output, 7)["error"],
            json!({
                "code": "validation", "message": format!("validation [validation_error]: {message}")
            })
        );
        let (untraced, none) = submit_reply(fixture, &["--no-trace"], None).await;
        assert_same_output(&output, &untraced);
        assert!(none.is_empty());
        assert_eq!(records.len(), 1);
        assert_trace(
            &records[0],
            json!({
                "op": "task submit", "task_id": TASK_ID, "corr": CORR, "exit": 7, "ok": false,
                "error": "validation", "reason": "completion_criteria_not_met"
            }),
        );
    }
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
