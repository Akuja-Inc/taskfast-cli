// SPDX-License-Identifier: MIT
//! What `events poll` and `events stream` leave in the state directory, and
//! what they print about it, through the real binary (gh#514).
//!
//! The two commands reach the directory differently on purpose (gh#296): poll
//! opens it once and keeps it, stream checks its path on each operation.
//! Rules: wiki/Commands-Events.md, "Event state" (where the files live, what
//! an unsafe directory or file does) and "Acking with `--ack-stdin`".

use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const A: &str = "00000000-0000-0000-0000-0000000000a1";
const B: &str = "00000000-0000-0000-0000-0000000000b2";
/// A made-up API key.
const KEY: &str = "test-key";

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A new 0700 directory, by its real path.
fn private_tempdir() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let real = tmp.path().canonicalize().unwrap();
    (tmp, real)
}

fn private_dir(path: &Path) {
    std::fs::create_dir(path).unwrap();
    chmod(path, 0o700);
}

fn state_file(dir: &Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), body).unwrap();
    chmod(&dir.join(name), 0o600);
}

/// Name, mode and bytes of each file in `dir`, sorted by name.
fn files(dir: &Path) -> Vec<(String, u32, String)> {
    let mut out: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                entry.metadata().unwrap().mode() & 0o7777,
                std::fs::read_to_string(entry.path()).unwrap(),
            )
        })
        .collect();
    out.sort();
    out
}

fn file(name: &str, body: &str) -> (String, u32, String) {
    (name.to_string(), 0o600, body.to_string())
}

fn taskfast(api_base: &str, config: &Path, events: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_taskfast"));
    cmd.env_clear()
        .env("TASKFAST_CONFIG", config)
        .args(["--env", "local", "--allow-custom-endpoints", "--no-trace"])
        .args(["--api-base", api_base, "--api-key", KEY, "events"])
        .args(events)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("{}: {e}", self.stdout))
    }

    fn event_ids(&self) -> Vec<String> {
        self.json()["data"]["events"]
            .as_array()
            .unwrap_or_else(|| panic!("no events: {}", self.stdout))
            .iter()
            .map(|e| e["event_id"].as_str().unwrap().to_string())
            .collect()
    }
}

async fn run(mut cmd: Command) -> Ran {
    let output = tokio::time::timeout(Duration::from_secs(20), cmd.output())
        .await
        .expect("taskfast hung")
        .unwrap();
    Ran {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

fn page(ids: &[&str], next_cursor: Option<&str>) -> ResponseTemplate {
    let data: Vec<Value> = ids
        .iter()
        .map(|id| {
            json!({
                "event_id": id,
                "event": "task_assigned",
                "occurred_at": "2026-10-10T00:00:00Z",
                "data": {},
            })
        })
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({
        "data": data,
        "meta": { "next_cursor": next_cursor, "has_more": false, "total_count": ids.len() },
    }))
}

/// A server that answers each `GET /agents/me/events` with `response`.
async fn events_server(response: impl wiremock::Respond + 'static) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me/events"))
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

/// The server got exactly one `GET /agents/me/events` for each entry of
/// `cursors`, in order, with that cursor, the default limit and the API key.
async fn assert_requests(server: &MockServer, cursors: &[Option<&str>]) {
    let sent: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            let keys: Vec<_> = request.headers.get_all("x-api-key").iter().collect();
            (
                request.method.to_string(),
                request.url.path().to_string(),
                request.url.query().unwrap_or_default().to_string(),
                format!("{keys:?}"),
                request.body.clone(),
            )
        })
        .collect();
    let expected: Vec<_> = cursors
        .iter()
        .map(|cursor| {
            let query = cursor.map_or_else(
                || "limit=25".to_string(),
                |cursor| format!("cursor={cursor}&limit=25"),
            );
            (
                "GET".to_string(),
                "/agents/me/events".to_string(),
                query,
                format!("{:?}", [KEY]),
                Vec::new(),
            )
        })
        .collect();
    assert_eq!(sent, expected);
}

fn push(id: &str) -> Value {
    json!(["1", null, "agent:me", "event", {
        "event_id": id,
        "event": "task_assigned",
        "task_id": null,
        "timestamp": "2026-10-10T00:00:00Z",
        "data": {},
    }])
}

/// A fake `AgentChannel`: it joins, then pushes each id the test sends, and
/// replies to each ack. Dropping the sender closes the socket. The task then
/// returns the upgrade request and each frame the client sent, in order.
#[allow(clippy::result_large_err)] // tungstenite's `Callback` fixes the type
async fn channel() -> (
    String,
    mpsc::UnboundedSender<&'static str>,
    JoinHandle<Vec<Value>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (tx, mut rx) = mpsc::unbounded_channel::<&'static str>();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut upgrade = Value::Null;
        let mut ws =
            tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, mut resp: Response| {
                let header = |name| {
                    let values = req.headers().get_all(name).iter();
                    values.map(|v| v.to_str().unwrap()).collect::<Vec<_>>()
                };
                upgrade = json!({
                    "uri": req.uri().to_string(),
                    "protocol": header("sec-websocket-protocol"),
                    "x-api-key": header("x-api-key"),
                    "authorization": header("authorization"),
                });
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("taskfast.v1"),
                );
                Ok(resp)
            })
            .await
            .unwrap();
        let mut seen = vec![upgrade];
        let frame = |message: Message| -> Option<Value> {
            match message {
                Message::Text(raw) => Some(serde_json::from_str(&raw).unwrap()),
                Message::Close(_) => None,
                other => panic!("unexpected message: {other:?}"),
            }
        };
        loop {
            let reply = tokio::select! {
                id = rx.recv() => match id {
                    Some(id) => push(id),
                    None => break,
                },
                message = ws.next() => {
                    let Some(Ok(message)) = message else { break };
                    let Some(sent) = frame(message) else { continue };
                    seen.push(sent.clone());
                    let response = match sent[3].as_str() {
                        Some("phx_join") => json!({}),
                        Some("ack") => json!({ "event_id": sent[4]["event_id"] }),
                        _ => continue,
                    };
                    json!([sent[0], sent[1], "agent:me", "phx_reply",
                        { "status": "ok", "response": response }])
                }
            };
            ws.send(Message::Text(reply.to_string().into()))
                .await
                .unwrap();
        }
        let _ = ws.close(None).await;
        while let Some(Ok(message)) = ws.next().await {
            seen.extend(frame(message));
        }
        seen
    });
    (base, tx, server)
}

/// What the client must have sent: the upgrade, the join, then one ack for
/// each id in `acked`.
fn client_traffic(acked: &[String]) -> Vec<Value> {
    let mut expected = vec![
        json!({
            "uri": "/socket/agent/websocket?vsn=2.0.0",
            "protocol": [format!("taskfast.v1, bearer.{KEY}")],
            "x-api-key": [],
            "authorization": [],
        }),
        json!(["1", "1", "agent:me", "phx_join", {}]),
    ];
    expected.extend(acked.iter().zip(2..).map(
        |(id, msg_ref)| json!(["1", msg_ref.to_string(), "agent:me", "ack", { "event_id": id }]),
    ));
    expected
}

struct Stream {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Lines<BufReader<ChildStdout>>,
    server: mpsc::UnboundedSender<&'static str>,
    received: JoinHandle<Vec<Value>>,
    acked: Vec<String>,
}

impl Stream {
    /// Start `events stream --no-reconnect` and wait until it has joined.
    async fn start(config: &Path, ack_stdin: bool) -> Self {
        let (base, server, received) = channel().await;
        let mut events = vec!["stream", "--no-reconnect"];
        if ack_stdin {
            events.push("--ack-stdin");
        }
        let mut cmd = taskfast(&base, config, &events);
        if ack_stdin {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut stream = Self {
            child,
            stdin,
            lines,
            server,
            received,
            acked: Vec::new(),
        };
        assert_eq!(stream.next().await, json!({ "sentinel": "connected" }));
        stream
    }

    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line())
            .await
            .expect("timed out waiting for stream output")
            .unwrap()
            .expect("stream exited early");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("non-JSON line {line:?}: {e}"))
    }

    /// Push `id` and wait until the stream prints it.
    async fn show(&mut self, id: &'static str) {
        self.server.send(id).unwrap();
        assert_eq!(self.next().await["event_id"], id);
    }

    async fn ack(&mut self, id: &str) {
        let stdin = self.stdin.as_mut().expect("started with --ack-stdin");
        stdin.write_all(format!("{id}\n").as_bytes()).await.unwrap();
        assert_eq!(
            self.next().await,
            json!({ "sentinel": "acked", "event_id": id })
        );
        self.acked.push(id.to_string());
    }

    /// Close the socket, check what the client sent, then return everything the
    /// stream wrote to stderr.
    async fn stop(mut self) -> String {
        drop(self.server);
        let status = tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("stream hung after the socket closed")
            .unwrap();
        assert_eq!(status.code(), Some(6), "--no-reconnect on a dropped socket");
        let received = tokio::time::timeout(Duration::from_secs(10), self.received)
            .await
            .expect("the socket did not close")
            .unwrap();
        assert_eq!(received, client_traffic(&self.acked));
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .await
            .unwrap();
        stderr
    }
}

fn ack_file(files: &[(String, u32, String)]) -> String {
    let name = &files
        .iter()
        .find(|(name, ..)| name.starts_with("events.acked."))
        .expect("an ack file")
        .0;
    let digest = &name["events.acked.".len()..];
    assert!(
        digest.len() == 16 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "{name}"
    );
    name.clone()
}

#[tokio::test]
async fn poll_and_stream_keep_the_names_bytes_and_modes_of_the_state_files() {
    let (_tmp, root) = private_tempdir();
    let state = root.join(".taskfast");
    let config = state.join("config.json");
    let server = events_server(page(&[A], Some("next-1"))).await;

    let poll = run(taskfast(&server.uri(), &config, &["poll"])).await;
    assert_eq!((poll.code, poll.stderr.as_str()), (Some(0), ""));
    assert_eq!(poll.event_ids(), [A]);
    assert_requests(&server, &[None]).await;

    let mut stream = Stream::start(&config, true).await;
    // A is seen but not acked, so the ack mode shows it again.
    stream.show(A).await;
    stream.ack(A).await;
    stream.show(B).await;
    stream.ack(B).await;
    assert_eq!(stream.stop().await, "");

    assert_eq!(std::fs::metadata(&state).unwrap().mode() & 0o7777, 0o700);
    let found = files(&state);
    let acked = ack_file(&found);
    assert_eq!(
        found,
        [
            file(".gitignore", "*\n"),
            file(&acked, &format!("{A}\n{B}\n")),
            file("events.cursor", "next-1"),
            // Each writer appends what it showed: poll wrote A, then the
            // stream wrote A and B.
            file("events.seen", &format!("{A}\n{A}\n{B}\n")),
        ]
    );
}

#[tokio::test]
async fn state_files_of_the_released_cli_still_load() {
    let (_tmp, state) = private_tempdir();
    state_file(&state, "events.cursor", " old-1\n");
    // An empty line, a line that is not an id, an "acked:" line of an older
    // release and no last newline.
    state_file(
        &state,
        "events.seen",
        &format!("\nlegacy line\nacked:{B}\n{A}"),
    );
    let server = events_server(page(&[A, B], None)).await;

    let poll = run(taskfast(
        &server.uri(),
        &state.join("config.json"),
        &["poll"],
    ))
    .await;

    assert_eq!((poll.code, poll.stderr.as_str()), (Some(0), ""));
    assert_eq!(poll.event_ids(), [B]);
    assert_requests(&server, &[Some("old-1")]).await;
}

#[tokio::test]
async fn poll_creates_a_missing_state_directory_at_open_and_stream_on_the_first_write() {
    let (_tmp, root) = private_tempdir();
    let polled = root.join("polled");
    let server = events_server(ResponseTemplate::new(401)).await;

    let poll = run(taskfast(
        &server.uri(),
        &polled.join("config.json"),
        &["poll"],
    ))
    .await;

    assert_eq!(poll.code, Some(3), "{}", poll.stderr);
    assert_requests(&server, &[None]).await;
    assert_eq!(files(&polled), []);

    let streamed = root.join("streamed");
    let mut stream = Stream::start(&streamed.join("config.json"), false).await;
    assert!(!streamed.exists());
    stream.show(A).await;
    stream.show(B).await;
    assert_eq!(stream.stop().await, "");
    assert_eq!(
        files(&streamed),
        [file("events.seen", &format!("{A}\n{B}\n"))]
    );
}

#[tokio::test]
async fn stream_follows_its_path_to_a_directory_that_was_replaced() {
    let (_tmp, root) = private_tempdir();
    let (state, moved) = (root.join("state"), root.join("moved"));
    private_dir(&state);
    let mut stream = Stream::start(&state.join("config.json"), false).await;
    std::fs::rename(&state, &moved).unwrap();

    stream.show(A).await;

    assert_eq!(stream.stop().await, "");
    assert_eq!(files(&state), [file("events.seen", &format!("{A}\n"))]);
    assert_eq!(files(&moved), []);
}

/// The refusal of a state directory that others can write to.
fn shared_dir(dir: &Path) -> String {
    let gid = std::fs::metadata(dir).unwrap().gid();
    format!(
        "refusing {}: directory is writable by group {gid} (mode 0770); keep the state in a directory only you can write",
        dir.display()
    )
}

fn seen_warning(what: &str) -> String {
    format!("warning: events seen-id file unusable ({what}); duplicates may be printed\n")
}

#[tokio::test]
async fn stream_in_a_directory_shared_after_startup_shows_events_warns_once_and_writes_nothing() {
    let (_tmp, state) = private_tempdir();
    let mut stream = Stream::start(&state.join("config.json"), false).await;
    chmod(&state, 0o770);

    stream.show(A).await;
    stream.show(B).await;
    let stderr = stream.stop().await;

    let seen = state.join("events.seen");
    assert_eq!(
        stderr,
        seen_warning(&format!("write {}: {}", seen.display(), shared_dir(&state)))
    );
    assert_eq!(files(&state), []);
}

#[tokio::test]
async fn a_refused_seen_file_is_named_by_its_real_path_in_poll_and_by_the_given_path_in_stream() {
    let (_tmp, root) = private_tempdir();
    let (real, alias) = (root.join("real"), root.join("alias"));
    private_dir(&real);
    symlink(&real, &alias).unwrap();
    state_file(&real, "events.seen", "");
    chmod(&real.join("events.seen"), 0o666);
    let config = alias.join("config.json");
    // Reading and appending both refuse the file, and only the first warns. The
    // warning starts with the command's path, the refusal with the real one.
    let refused = |shown: &Path| {
        seen_warning(&format!(
            "read {}: refusing {}: file is writable by others (mode 0666); remove group and other write from the file",
            shown.join("events.seen").display(),
            real.join("events.seen").display()
        ))
    };

    let server = events_server(page(&[A], None)).await;
    let poll = run(taskfast(&server.uri(), &config, &["poll"])).await;
    assert_eq!(poll.code, Some(0));
    assert_eq!(poll.event_ids(), [A]);
    assert_eq!(poll.stderr, refused(&real));
    assert_requests(&server, &[None]).await;

    let mut stream = Stream::start(&config, false).await;
    stream.show(A).await;
    assert_eq!(stream.stop().await, refused(&alias));
}

fn cursor_warning(dir: &Path) -> String {
    format!(
        "warning: failed to persist events cursor: {}\n",
        shared_dir(dir)
    )
}

/// A server that shares the state directory while the request is in flight.
async fn sharing_server(state: &Path, next_cursor: Option<&'static str>) -> MockServer {
    let state = state.to_path_buf();
    events_server(move |_: &wiremock::Request| {
        chmod(&state, 0o770);
        page(&[A], next_cursor)
    })
    .await
}

#[tokio::test]
async fn a_refused_cursor_save_still_shows_the_page_and_the_next_poll_shows_it_again() {
    let (_tmp, state) = private_tempdir();
    state_file(&state, "events.cursor", "old");
    let server = sharing_server(&state, Some("new")).await;
    let config = state.join("config.json");

    for _ in 0..2 {
        chmod(&state, 0o700);
        let poll = run(taskfast(&server.uri(), &config, &["poll"])).await;
        assert_eq!(poll.code, Some(0));
        assert_eq!(poll.event_ids(), [A]);
        assert_eq!(poll.stderr, cursor_warning(&state));
        assert_eq!(files(&state), [file("events.cursor", "old")]);
    }

    assert_requests(&server, &[Some("old"), Some("old")]).await;
}

#[tokio::test]
async fn a_page_without_a_next_cursor_is_not_remembered_in_a_directory_shared_during_the_request() {
    let (_tmp, state) = private_tempdir();
    let server = sharing_server(&state, None).await;

    let poll = run(taskfast(
        &server.uri(),
        &state.join("config.json"),
        &["poll"],
    ))
    .await;

    assert_eq!(poll.code, Some(0));
    assert_eq!(poll.event_ids(), [A]);
    assert_eq!(poll.stderr, cursor_warning(&state));
    assert_eq!(files(&state), []);
    assert_requests(&server, &[None]).await;
}

#[tokio::test]
async fn switched_off_state_is_neither_read_nor_written_nor_created() {
    let (_tmp, root) = private_tempdir();
    let (full, missing) = (root.join("full"), root.join("missing"));
    private_dir(&full);
    state_file(&full, "events.cursor", "saved");
    state_file(&full, "events.seen", &format!("{A}\n"));
    let before = files(&full);
    let server = events_server(page(&[A], Some("next"))).await;

    for state in [&full, &missing] {
        let config = state.join("config.json");
        let dash = taskfast(&server.uri(), &config, &["poll", "--cursor", "-"]);
        let mut by_env = taskfast(&server.uri(), &config, &["poll"]);
        by_env.env("TASKFAST_NO_CURSOR_STATE", "1");
        for cmd in [dash, by_env] {
            let poll = run(cmd).await;
            assert_eq!((poll.code, poll.stderr.as_str()), (Some(0), ""));
            assert_eq!(poll.event_ids(), [A]);
        }
    }

    assert_requests(&server, &[None; 4]).await;
    assert_eq!(files(&full), before);
    assert!(!missing.exists());
}

#[tokio::test]
async fn stream_reads_acked_before_seen_and_writes_seen_before_acked() {
    let (_tmp, state) = private_tempdir();
    let config = state.join("config.json");
    // The warning comes once for each file, so each stderr line names one.
    let lines = |verb: &str, first: &str, second: &str, why: &str| {
        [first, second]
            .map(|name| seen_warning(&format!("{verb} {}: {why}", state.join(name).display())))
            .concat()
    };

    let mut stream = Stream::start(&config, true).await;
    chmod(&state, 0o770);
    stream.show(A).await;
    stream.ack(A).await;
    let written = stream.stop().await;

    // The ack file name depends on the socket address, so read it back.
    let acked = written
        .split(" events seen-id file unusable (write ")
        .nth(2)
        .and_then(|line| line.split(": ").next())
        .map(|p| Path::new(p).file_name().unwrap().to_str().unwrap())
        .expect("a second write warning");
    assert!(acked.starts_with("events.acked."), "{written}");
    assert_eq!(
        written,
        lines("write", "events.seen", acked, &shared_dir(&state))
    );

    let restarted = Stream::start(&config, true).await.stop().await;
    let acked = restarted
        .split("(read ")
        .nth(1)
        .and_then(|line| line.split(": ").next())
        .map(|p| Path::new(p).file_name().unwrap().to_str().unwrap())
        .expect("a read warning");
    assert!(acked.starts_with("events.acked."), "{restarted}");
    assert_eq!(
        restarted,
        lines("read", acked, "events.seen", &shared_dir(&state))
    );
}
