// SPDX-License-Identifier: MIT
//! Contract test for `taskfast events stream --ack-stdin` (gh#169).
//!
//! Runs the real binary against a fake Phoenix channel that mirrors the
//! server's `AgentChannel`: one event in flight, the next one pushed only
//! after the in-flight one is acked over the socket. If the stream stops
//! acking on its own WebSocket, event B never arrives and the test times out.

use std::process::Stdio;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::TcpListener;
use tokio::process::{ChildStdout, Command};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

const EVENT_A: &str = "00000000-0000-0000-0000-0000000000a1";
const EVENT_B: &str = "00000000-0000-0000-0000-0000000000b2";

static BINARY_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn text(frame: Value) -> Message {
    Message::Text(frame.to_string().into())
}

fn push(event_id: &str) -> Message {
    text(json!(["1", null, "agent:me", "event", {
        "event_id": event_id,
        "event": "task_assigned",
        "task_id": null,
        "timestamp": "2026-10-10T00:00:00Z",
        "data": {},
    }]))
}

/// Fake `AgentChannel`: join → push A → only on `ack` for A, reply and push B.
// The handshake callback's large `Err` type is fixed by tungstenite's `Callback` trait.
#[allow(clippy::result_large_err)]
async fn fake_channel(
    listener: TcpListener,
    bearer: &'static str,
    gate: Option<tokio::sync::oneshot::Receiver<()>>,
) {
    let mut gate = gate;
    let (tcp, _) = listener.accept().await.unwrap();
    let mut ws = tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, mut resp: Response| {
        let offered = req
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            offered
                .split(',')
                .any(|p| p.trim() == format!("bearer.{bearer}")),
            "bearer subprotocol missing from handshake"
        );
        // The CLI treats a handshake without this subprotocol as an auth failure.
        resp.headers_mut().insert(
            "sec-websocket-protocol",
            HeaderValue::from_static("taskfast.v1"),
        );
        Ok(resp)
    })
    .await
    .unwrap();

    while let Some(Ok(msg)) = ws.next().await {
        let Message::Text(raw) = msg else { continue };
        let frame: Value = serde_json::from_str(&raw).unwrap();
        let (join_ref, msg_ref, payload) = (&frame[0], &frame[1], &frame[4]);
        match frame[3].as_str().unwrap_or("") {
            "phx_join" => {
                let reply = json!([join_ref, msg_ref, "agent:me", "phx_reply",
                    { "status": "ok", "response": {} }]);
                ws.send(text(reply)).await.unwrap();
                if let Some(rx) = gate.take() {
                    let _ = rx.await;
                }
                ws.send(push(EVENT_A)).await.unwrap();
            }
            "ack" if payload["event_id"] == EVENT_A => {
                let reply = json!([join_ref, msg_ref, "agent:me", "phx_reply",
                    { "status": "ok", "response": { "event_id": EVENT_A } }]);
                ws.send(text(reply)).await.unwrap();
                ws.send(push(EVENT_B)).await.unwrap();
            }
            _ => {}
        }
    }
}

/// Next stdout JSONL line. The server's ack timeout is 300 s, so 10 s
/// cannot be satisfied by a redelivery — only by a real ack.
async fn next_json(lines: &mut Lines<BufReader<ChildStdout>>) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .expect("timed out waiting for stream output")
        .expect("read stdout")
        .expect("stream exited early");
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("non-JSON line {line:?}: {e}"))
}

#[tokio::test]
async fn ack_stdin_acks_over_socket_and_unblocks_next_event() {
    let _serial = BINARY_TESTS.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(fake_channel(listener, "test-key", None));
    let cfg = private_tempdir();

    let mut child = Command::new(env!("CARGO_BIN_EXE_taskfast"))
        .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
        .args(["--api-base", &format!("http://127.0.0.1:{port}")])
        .args(["--api-key", "test-key"])
        .args(["events", "stream", "--ack-stdin", "--no-reconnect"])
        .env("TASKFAST_CONFIG", cfg.path().join("config.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();

    assert_eq!(
        next_json(&mut lines).await,
        json!({ "sentinel": "connected" })
    );
    assert_eq!(next_json(&mut lines).await["event_id"], EVENT_A);

    stdin
        .write_all(format!("{EVENT_A}\n").as_bytes())
        .await
        .unwrap();

    assert_eq!(
        next_json(&mut lines).await,
        json!({ "sentinel": "acked", "event_id": EVENT_A })
    );
    assert_eq!(next_json(&mut lines).await["event_id"], EVENT_B);

    // SIGTERM must exit promptly even though the host still holds stdin
    // open and an ack read is pending.
    let pid = child.id().unwrap().to_string();
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(killed.success());
    assert_eq!(
        next_json(&mut lines).await,
        json!({ "sentinel": "closing" })
    );
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("stream hung on exit with stdin open")
        .unwrap();
    assert!(status.success(), "{status:?}");
    drop(stdin);
}

#[tokio::test]
async fn closed_stdout_pipe_exits_6_without_recording_the_event() {
    let _serial = BINARY_TESTS.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (go, gate) = tokio::sync::oneshot::channel();
    tokio::spawn(fake_channel(listener, "test-key", Some(gate)));
    let cfg = private_tempdir();

    let mut child = Command::new(env!("CARGO_BIN_EXE_taskfast"))
        .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
        .args(["--api-base", &format!("http://127.0.0.1:{port}")])
        .args(["--api-key", "test-key"])
        .args(["events", "stream"])
        .env("TASKFAST_CONFIG", cfg.path().join("config.json"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(
        next_json(&mut lines).await,
        json!({ "sentinel": "connected" })
    );
    drop(lines);
    go.send(()).unwrap();

    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("stream hung after its stdout closed")
        .unwrap();
    assert_eq!(status.code(), Some(6));
    let seen = std::fs::read_to_string(cfg.path().join("events.seen")).unwrap_or_default();
    assert!(!seen.contains(EVENT_A), "{seen:?}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn full_stdout_exits_6() {
    let _serial = BINARY_TESTS.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(fake_channel(listener, "test-key", None));
    let cfg = private_tempdir();
    let full = || {
        std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap()
    };

    let mut child = Command::new(env!("CARGO_BIN_EXE_taskfast"))
        .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
        .args(["--api-base", &format!("http://127.0.0.1:{port}")])
        .args(["--api-key", "test-key"])
        .args(["events", "stream"])
        .env("TASKFAST_CONFIG", cfg.path().join("config.json"))
        .stdin(Stdio::null())
        .stdout(Stdio::from(full()))
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("stream hung with a full stdout")
        .unwrap();
    assert_eq!(status.code(), Some(6));
}

#[tokio::test]
async fn disabled_persistence_ignores_on_disk_seen_ids() {
    let _serial = BINARY_TESTS.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(fake_channel(listener, "test-key", None));
    let cfg = private_tempdir();
    std::fs::write(cfg.path().join("events.seen"), format!("{EVENT_A}\n")).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_taskfast"))
        .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
        .args(["--api-base", &format!("http://127.0.0.1:{port}")])
        .args(["--api-key", "test-key"])
        .args(["events", "stream", "--no-reconnect"])
        .env("TASKFAST_CONFIG", cfg.path().join("config.json"))
        .env("TASKFAST_NO_CURSOR_STATE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(
        next_json(&mut lines).await,
        json!({ "sentinel": "connected" })
    );
    let first = next_json(&mut lines).await;
    assert_eq!(first["event"], "task_assigned", "{first}");
    assert_eq!(first["event_id"], EVENT_A);
}

async fn run_stream_with_base(args: &[&str]) -> (Option<i32>, String, String) {
    let _serial = BINARY_TESTS.lock().await;
    let cfg = private_tempdir();
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .args(["--no-trace", "--api-key", "dummy-key"])
            .args(args)
            .args(["events", "stream"])
            .env("TASKFAST_CONFIG", cfg.path().join("config.json"))
            .env_remove("TASKFAST_ALLOW_CUSTOM_ENDPOINTS")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("stream did not exit on a rejected endpoint")
    .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[tokio::test]
async fn unsupported_scheme_prints_no_endpoint() {
    for base in [
        "ftp://user:secret@proxy.invalid:2121/x?token=secret",
        "https:/dummy-route-token",
    ] {
        let (code, stdout, stderr) = run_stream_with_base(&[
            "--env",
            "prod",
            "--allow-custom-endpoints",
            "--api-base",
            base,
        ])
        .await;
        assert_eq!(code, Some(2));
        assert!(stdout.contains("<redacted endpoint>"), "{stdout}");
        assert!(stdout.contains("--api-base"), "{stdout}");
        assert!(stdout.contains("custom_endpoints_allowed"), "{stdout}");
        for out in [&stdout, &stderr] {
            for leak in ["secret", "dummy-route-token", "proxy.invalid"] {
                assert!(!out.contains(leak), "{leak}: {out}");
            }
        }
    }
}

#[tokio::test]
async fn endpoint_guard_prints_no_endpoint() {
    for base in [
        "https://user:secret@evil.invalid:8443/x?token=secret",
        "https:///dummy-route-token",
    ] {
        let (code, stdout, stderr) =
            run_stream_with_base(&["--env", "prod", "--api-base", base]).await;
        assert_eq!(code, Some(2));
        assert!(stdout.contains("<redacted endpoint>"), "{stdout}");
        assert!(stdout.contains("--api-base"), "{stdout}");
        for out in [&stdout, &stderr] {
            for leak in ["secret", "dummy-route-token", "evil.invalid"] {
                assert!(!out.contains(leak), "{leak}: {out}");
            }
        }
    }
}

const LOG_KEY: &str = "dummy-key-never-log-7c41";

async fn run_logged(args: &[&str]) -> String {
    let cfg = private_tempdir();
    let out = tokio::time::timeout(
        Duration::from_secs(15),
        Command::new(env!("CARGO_BIN_EXE_taskfast"))
            .args(["--no-trace", "--api-key", LOG_KEY])
            .args(args)
            .env("TASKFAST_CONFIG", cfg.path().join("config.json"))
            .env("RUST_LOG", "trace,tungstenite::handshake::client=trace")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("command did not exit")
    .unwrap();
    let mut all = String::from_utf8_lossy(&out.stdout).to_string();
    all.push_str(&String::from_utf8_lossy(&out.stderr));
    all
}

#[tokio::test]
async fn verbose_logs_never_contain_the_api_key_over_websocket() {
    let _serial = BINARY_TESTS.lock().await;
    for level in [
        "--verbose=trace",
        "--verbose=tungstenite=trace",
        "--verbose=tungstenite::handshake::client=trace",
        "--verbose=trace,tungstenite::protocol=trace",
        "--verbose=tokio_tungstenite=trace,hyper_util=trace,rustls=trace",
    ] {
        for format in ["text", "json"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(fake_channel(listener, LOG_KEY, None));
            let all = run_logged(&[
                "--env",
                "local",
                "--allow-custom-endpoints",
                "--api-base",
                &format!("http://127.0.0.1:{port}"),
                level,
                "--log-format",
                format,
                "events",
                "stream",
                "--once",
                "--no-reconnect",
            ])
            .await;
            assert!(all.contains(EVENT_A), "stream did not run: {all}");
            assert!(!all.contains(LOG_KEY), "{level} {format}: {all}");
        }
    }
}

#[tokio::test]
async fn verbose_logs_never_contain_the_api_key_over_http() {
    let _serial = BINARY_TESTS.lock().await;
    let server = wiremock::MockServer::start().await;
    for level in ["--verbose=trace", "--verbose=hyper=trace,reqwest=trace"] {
        let all = run_logged(&[
            "--env",
            "local",
            "--allow-custom-endpoints",
            "--api-base",
            &server.uri(),
            level,
            "events",
            "poll",
        ])
        .await;
        assert!(!all.contains(LOG_KEY), "{level}: {all}");
    }
    assert!(!server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn transport_errors_do_not_echo_the_request_url() {
    let _serial = BINARY_TESTS.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            drop(stream);
        }
    });
    let all = run_logged(&[
        "--env",
        "local",
        "--allow-custom-endpoints",
        "--api-base",
        &format!("http://127.0.0.1:{port}/dummy-route-token"),
        "events",
        "poll",
    ])
    .await;
    let envelope: Value = serde_json::from_str(all.lines().next().unwrap()).unwrap();
    assert_eq!(envelope["error"]["code"], "network", "{all}");
    assert!(!all.contains("dummy-route-token"), "{all}");
    acceptor.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn seen_file_writable_by_others_does_not_suppress_events() {
    use std::os::unix::fs::PermissionsExt;
    let _serial = BINARY_TESTS.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(fake_channel(listener, "test-key", None));
    let cfg = private_tempdir();
    let seen = cfg.path().join("events.seen");
    std::fs::write(&seen, format!("{EVENT_A}\n")).unwrap();
    std::fs::set_permissions(&seen, std::fs::Permissions::from_mode(0o666)).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_taskfast"))
        .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
        .args(["--api-base", &format!("http://127.0.0.1:{port}")])
        .args(["--api-key", "test-key"])
        .args(["events", "stream", "--no-reconnect"])
        .env("TASKFAST_CONFIG", cfg.path().join("config.json"))
        .env_remove("TASKFAST_NO_CURSOR_STATE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(
        next_json(&mut lines).await,
        json!({ "sentinel": "connected" })
    );
    let first = next_json(&mut lines).await;
    assert_eq!(first["event"], "task_assigned", "{first}");
    assert_eq!(first["event_id"], EVENT_A);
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

#[cfg(unix)]
#[tokio::test]
async fn once_with_ack_stdin_leaves_piped_stdin_unread() {
    use std::io::Seek;

    let _serial = BINARY_TESTS.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(fake_channel(listener, "test-key", None));
    let cfg = private_tempdir();
    let input = cfg.path().join("stdin.txt");
    std::fs::write(&input, format!("{EVENT_A}\n")).unwrap();
    let mut stdin = std::fs::File::open(&input).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_taskfast"))
        .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
        .args(["--api-base", &format!("http://127.0.0.1:{port}")])
        .args(["--api-key", "test-key"])
        .args(["events", "stream", "--once", "--ack-stdin"])
        .env("TASKFAST_CONFIG", cfg.path().join("config.json"))
        .stdin(Stdio::from(stdin.try_clone().unwrap()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("one-shot stream did not exit")
        .unwrap();

    assert!(status.success());
    assert_eq!(stdin.stream_position().unwrap(), 0);
}
