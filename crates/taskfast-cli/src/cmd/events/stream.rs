// SPDX-License-Identifier: MIT
//! `taskfast events stream` — long-running WebSocket tail on `/socket/agent`.
//!
//! # Contract
//!
//! Stdout is JSONL. Each line is either an event payload (matching the
//! AsyncAPI `components.messages` shape) or a sentinel frame:
//!
//! * `{"sentinel":"connected"}`    — initial join succeeded.
//! * `{"sentinel":"reconnecting"}` — transport dropped; backoff started.
//! * `{"sentinel":"resumed"}`      — reconnect succeeded; backlog drains.
//! * `{"sentinel":"closing"}`      — SIGINT/SIGTERM received; exiting 0.
//! * `{"sentinel":"auth_failed"}`  — server rejected the API key; exits 3.
//!   Best effort: if stdout is closed it is not written, so rely on the exit code.
//! * `{"sentinel":"acked","event_id":"…"}` — server confirmed an ack sent
//!   via `--ack-stdin`.
//!
//! # Exit codes
//!
//! Through [`crate::exit::ExitCode`]: `0` clean shutdown or `--once`
//! done; `2` usage error (missing, empty or invalid API key; bad base URL; malformed
//! WebSocket host or port);
//! `3` auth (handshake 401/403, an upgrade that selects only the offered bearer subprotocol,
//! or a join error; the `auth_failed` sentinel is best effort). An upgrade
//! with no, an unoffered, a non-ASCII or a duplicated subprotocol header is a
//! malformed upgrade and takes the reconnect path (`6` under `--no-reconnect`); `4` rate limited (HTTP 429 on
//! the upgrade under `--no-reconnect`; otherwise it reconnects with backoff);
//! `6` server/network (the connection dropped under `--no-reconnect`, or stdout
//! closed).
//!
//! # Auth
//!
//! The API key is sent via the `Sec-WebSocket-Protocol` handshake header
//! (`taskfast.v1, bearer.<key>`). Keeping credentials off the URL line
//! keeps them out of proxy access logs and browser history-like caches.
//!
//! # Ack mechanic
//!
//! The server keeps one event in flight and pushes the next only after the
//! current one is acked as an `ack` message on this channel — there is no
//! HTTP ack route, and a second socket would kick this one (one socket per
//! agent). With `--ack-stdin` the stream reads event ids from stdin, one
//! per line, and sends each as `[join_ref, ref, "agent:me", "ack",
//! {"event_id": id}]`. Write the id after handling the event to keep
//! at-least-once delivery.
//!
//! The server only replies to an ack for the in-flight event; a stale id
//! gets no reply and no `acked` sentinel. Ids written while the socket is
//! down wait in the pipe until rejoin. An event printed but not yet acked is
//! held: when the server re-sends it the stream neither prints nor acks it,
//! so the server keeps waiting for the consumer. Once the id was written, a
//! lost ack is repeated by the stream itself when the server re-sends the
//! event, without printing it. A restart forgets events not yet acked, so
//! they are printed again. If stdin closes while an event awaits its ack, the
//! stream exits `6` with a message and records nothing. Without `--ack-stdin` the stream acks nothing when
//! it prints; it acks the server's re-sent copy after the ack timeout.
//!
//! # Protocol
//!
//! Phoenix Channels v2 JSON envelope: `[join_ref, msg_ref, topic, event, payload]`.
//! The server pushes marketplace events as `event == "event"`. Heartbeat
//! every 30s on topic `"phoenix"`. Reconnect uses exponential backoff
//! (1s → 2s → 4s → … → 30s cap, back to 1s after a join); same backlog replays from cursor on
//! resume (server-side state).

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::Notify;
use tokio::time::{sleep, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::tungstenite::ClientRequestBuilder;

use super::super::{CmdError, Ctx};

#[derive(Debug, Parser)]
pub struct StreamArgs {
    /// Exit after the first backlog drain (join + any pushes delivered
    /// before an idle moment). Intended for integration tests; production
    /// callers leave this off and the stream runs until SIGTERM/SIGINT.
    #[arg(long)]
    pub once: bool,

    /// Exit on first transport drop instead of reconnecting. Reverts to the
    /// pre-auto-reconnect behaviour for callers that own the respawn loop
    /// themselves (e.g. systemd unit with `Restart=on-failure`).
    #[arg(long)]
    pub no_reconnect: bool,

    /// Read event ids from stdin, one per line, and ack each on this
    /// stream's socket. The server holds every later event until the
    /// in-flight one is acked, so write the id after handling the event.
    #[arg(long)]
    pub ack_stdin: bool,
}

/// Topic the CLI joins on the socket.
const TOPIC: &str = "agent:me";
/// Ref of the `phx_join` push; its reply carries the same ref.
const JOIN_REF: &str = "1";
/// Phoenix heartbeat cadence. Matches the server default.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
/// Reconnect backoff ceiling.
const RECONNECT_CAP: Duration = Duration::from_secs(30);
const RECONNECT_INITIAL: Duration = Duration::from_secs(1);

struct Backoff {
    current: Duration,
}

impl Backoff {
    fn new() -> Self {
        Self {
            current: RECONNECT_INITIAL,
        }
    }

    fn reset(&mut self) {
        self.current = RECONNECT_INITIAL;
    }

    fn next_wait(&mut self) -> Duration {
        let wait = self.current;
        self.current = (self.current * 2).min(RECONNECT_CAP);
        wait
    }
}

/// Entry point. Returns a process exit code because the stream sidesteps
/// the envelope wrapper: error envelopes would contaminate the JSONL
/// stream and swallow stdout buffering semantics.
pub async fn run(ctx: &Ctx, args: StreamArgs) -> ExitCode {
    let ack_stdin = args.ack_stdin && !args.once;
    run_with(ctx, args, &mut std::io::stdout(), move || {
        (
            ack_stdin.then(spawn_stdin_reader),
            install_shutdown_signal(),
        )
    })
    .await
}

type WsRequest = tokio_tungstenite::tungstenite::handshake::client::Request;

fn connection_target(ctx: &Ctx) -> Result<WsRequest, CmdError> {
    let api_key = ctx.api_key.as_deref().ok_or(CmdError::MissingApiKey)?;
    let ws_url = ws_url_from_base(ctx.base_url())?;
    build_request(&ws_url, api_key)
}

async fn run_with(
    ctx: &Ctx,
    args: StreamArgs,
    out: &mut (dyn Write + Send),
    live: impl FnOnce() -> (Option<UnboundedReceiver<String>>, ShutdownToken),
) -> ExitCode {
    let request = match connection_target(ctx) {
        Ok(target) => target,
        Err(e) => {
            emit_error_envelope(out, ctx, &e);
            return e.exit_code().into();
        }
    };
    let (ack_rx, shutdown) = live();
    let intake = Arc::new(std::sync::Mutex::new(
        super::intake::EventIntake::for_stream(ctx, args.ack_stdin, &request.uri().to_string()),
    ));

    let input = ack_rx
        .filter(|_| !args.once)
        .map(|rx| AckInput::spawn(rx, intake.clone()));

    let code = tokio::select! {
        code = stream_loop(out, &request, &args, &shutdown, input.as_ref(), &intake) => code,
        () = ack_input_dead(input.as_ref(), &intake) => ack_input_closed(),
    };
    code
}

async fn stream_loop(
    out: &mut (dyn Write + Send),
    request: &WsRequest,
    args: &StreamArgs,
    shutdown: &ShutdownToken,
    input: Option<&AckInput>,
    intake: &std::sync::Mutex<super::intake::EventIntake>,
) -> ExitCode {
    let mut backoff = Backoff::new();
    let mut ever_joined = false;

    loop {
        if shutdown.is_cancelled() {
            let _ = emit_sentinel(out, "closing");
            return ExitCode::SUCCESS;
        }

        match run_once(
            &mut *out,
            request,
            &mut ever_joined,
            &mut backoff,
            args.once,
            shutdown,
            input,
            intake,
        )
        .await
        {
            ConnectOutcome::AuthFailed => {
                let _ = emit_sentinel(out, "auth_failed");
                return crate::exit::ExitCode::Auth.into();
            }
            ConnectOutcome::BadEventId => return bad_event_id(),
            ConnectOutcome::Shutdown => {
                let _ = emit_sentinel(out, "closing");
                return ExitCode::SUCCESS;
            }
            ConnectOutcome::OnceDone => {
                return ExitCode::SUCCESS;
            }
            ConnectOutcome::OutputClosed => {
                return crate::exit::ExitCode::Server.into();
            }
            ConnectOutcome::RateLimited => {
                if args.no_reconnect {
                    return crate::exit::ExitCode::RateLimited.into();
                }
            }
            ConnectOutcome::Disconnected => {
                // Fall through to reconnect loop below.
            }
        }

        if args.no_reconnect {
            // Surface the drop as a non-zero exit so supervisors (systemd,
            // k8s) see it as a failure and respawn under their own policy.
            return crate::exit::ExitCode::Server.into();
        }

        if emit_sentinel(out, "reconnecting").is_err() {
            return crate::exit::ExitCode::Server.into();
        }
        let wait = backoff.next_wait();
        tokio::select! {
            () = sleep(wait) => {},
            () = shutdown.cancelled() => {
                let _ = emit_sentinel(out, "closing");
                return ExitCode::SUCCESS;
            }
        }
    }
}

fn register_flushed(
    intake: &std::sync::Mutex<super::intake::EventIntake>,
    input: Option<&AckInput>,
    event_id: &str,
) {
    let mut guard = intake.lock().unwrap();
    guard.stream_emitted(event_id);
    if input.is_some_and(|input| input.has(event_id)) {
        guard.stream_acked(event_id);
    }
}

#[cfg(test)]
static PUMPED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn bad_event_id() -> ExitCode {
    let _ = writeln!(
        std::io::stderr(),
        "events stream: the server sent an event id that cannot be acked on stdin (empty, padded with whitespace or containing a newline); not printing it"
    );
    crate::exit::ExitCode::Server.into()
}

fn id_survives_stdin(id: &str) -> bool {
    !id.is_empty() && id.trim() == id && !id.contains(['\n', '\r'])
}

fn ack_input_closed() -> ExitCode {
    let _ = writeln!(
        std::io::stderr(),
        "events stream: stdin closed while an event awaits its ack; exiting so the next run prints it again"
    );
    crate::exit::ExitCode::Server.into()
}

enum ConnectOutcome {
    BadEventId,
    AuthFailed,
    RateLimited,
    Shutdown,
    OnceDone,
    OutputClosed,
    Disconnected,
}

async fn run_once(
    out: &mut (dyn Write + Send),
    request: &WsRequest,
    ever_joined: &mut bool,
    backoff: &mut Backoff,
    once: bool,
    shutdown: &ShutdownToken,
    input: Option<&AckInput>,
    intake: &std::sync::Mutex<super::intake::EventIntake>,
) -> ConnectOutcome {
    let (ws, resp) = match tokio_tungstenite::connect_async(fresh_handshake_request(request)).await
    {
        Ok(v) => v,
        Err(e) => {
            if is_auth_error(&e) {
                return ConnectOutcome::AuthFailed;
            }
            if is_rate_limited(&e) {
                return ConnectOutcome::RateLimited;
            }
            return ConnectOutcome::Disconnected;
        }
    };

    match resp
        .headers()
        .get_all("sec-websocket-protocol")
        .iter()
        .collect::<Vec<_>>()
        .as_slice()
    {
        [v] if v.as_bytes() == b"taskfast.v1" => {}
        [v] if v.as_bytes().starts_with(b"bearer.") => return ConnectOutcome::AuthFailed,
        _ => return ConnectOutcome::Disconnected,
    }

    let (mut sink, mut source) = ws.split();

    // Phoenix join
    let join_msg = phx_frame(JOIN_REF, JOIN_REF, TOPIC, "phx_join", json!({}));
    if sink.send(Message::Text(join_msg.into())).await.is_err() {
        return ConnectOutcome::Disconnected;
    }

    // Await join reply before announcing connected.
    let mut join_acked = false;
    let mut msg_ref: u64 = 1;
    let mut heartbeat_next = Instant::now() + HEARTBEAT_INTERVAL;

    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                let _ = sink.send(Message::Close(None)).await;
                return ConnectOutcome::Shutdown;
            }
            () = sleep_until(heartbeat_next) => {
                msg_ref += 1;
                let hb = phx_frame_null_join(&msg_ref.to_string(), "phoenix", "heartbeat", json!({}));
                if sink.send(Message::Text(hb.into())).await.is_err() {
                    return ConnectOutcome::Disconnected;
                }
                heartbeat_next = Instant::now() + HEARTBEAT_INTERVAL;
            }
            id = next_ack(input), if join_acked => {
                let id = id.trim();
                if id.is_empty() {
                    continue;
                }
                intake.lock().unwrap().stream_acked(id);
                msg_ref += 1;
                let ack = phx_frame(JOIN_REF, &msg_ref.to_string(), TOPIC, "ack", json!({ "event_id": id }));
                if sink.send(Message::Text(ack.into())).await.is_err() {
                    return ConnectOutcome::Disconnected;
                }
            }
            frame = source.next() => {
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        let parsed: Value = match serde_json::from_str(&text) {
                            Ok(v) => v,
                            Err(e) => {
                                tracing::warn!(
                                    target: "taskfast::events",
                                    error = %e,
                                    "WS text frame was not valid JSON; surfacing as unparseable"
                                );
                                intake.lock().unwrap().record_unparseable();
                                if emit_unparseable(out, &text, &e.to_string()).is_err() {
                                    return ConnectOutcome::OutputClosed;
                                }
                                continue;
                            }
                        };
                        match classify_frame(&parsed) {
                            FrameKind::JoinOk => {
                                if !join_acked {
                                    join_acked = true;
                                    let sentinel = if *ever_joined { "resumed" } else { "connected" };
                                    *ever_joined = true;
                                    backoff.reset();
                                    if emit_sentinel(out, sentinel).is_err() {
                                        return ConnectOutcome::OutputClosed;
                                    }
                                }
                            }
                            FrameKind::JoinError => {
                                return ConnectOutcome::AuthFailed;
                            }
                            FrameKind::Event(payload) => {
                                let class = intake.lock().unwrap().classify_stream_payload(&payload);
                                match class {
                                    super::intake::StreamClass::AwaitingAck => {}
                                    super::intake::StreamClass::Item(super::intake::StreamItemOutcome::Duplicate { event_id }) => {
                                        // Duplicate (replay after a lost ack): re-ack so the
                                        // server moves on, print nothing.
                                        msg_ref += 1;
                                        let ack = phx_frame(JOIN_REF, &msg_ref.to_string(), TOPIC, "ack", json!({ "event_id": event_id }));
                                        if sink.send(Message::Text(ack.into())).await.is_err() {
                                            return ConnectOutcome::Disconnected;
                                        }
                                    }
                                    super::intake::StreamClass::Item(super::intake::StreamItemOutcome::Accepted { event_id }) => {
                                        if input.is_some() && !id_survives_stdin(&event_id) {
                                            return ConnectOutcome::BadEventId;
                                        }
                                        if emit_event(out, &payload).is_err() {
                                            return ConnectOutcome::OutputClosed;
                                        }
                                        register_flushed(intake, input, &event_id);
                                        if let Some(input) = input {
                                            input.wake();
                                        }
                                        if once {
                                            let _ = sink.send(Message::Close(None)).await;
                                            return ConnectOutcome::OnceDone;
                                        }
                                    }
                                    super::intake::StreamClass::Item(super::intake::StreamItemOutcome::Malformed { error }) => {
                                        if emit_unparseable(out, &payload.to_string(), &error).is_err() {
                                            return ConnectOutcome::OutputClosed;
                                        }
                                        if once {
                                            let _ = sink.send(Message::Close(None)).await;
                                            return ConnectOutcome::OnceDone;
                                        }
                                    }
                                }
                            }
                            FrameKind::Acked(id) => {
                                if emit_event(out, &json!({ "sentinel": "acked", "event_id": id })).is_err() {
                                    return ConnectOutcome::OutputClosed;
                                }
                            }
                            FrameKind::Ignored => {}
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = sink.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        return ConnectOutcome::Disconnected;
                    }
                    Some(Err(_)) => {
                        return ConnectOutcome::Disconnected;
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Read stdin on a plain thread. tokio's stdin read can't be cancelled, so
/// a pending read would hold the runtime open at exit for as long as the
/// host keeps the pipe open; a detached thread doesn't.
fn spawn_stdin_reader() -> UnboundedReceiver<String> {
    let (tx, rx) = unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

struct AckShared {
    lines: std::sync::Mutex<VecDeque<String>>,
    closed: AtomicBool,
    wake: Notify,
}

struct AckInput {
    shared: Arc<AckShared>,
    pump: tokio::task::JoinHandle<()>,
}

impl Drop for AckInput {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

impl AckInput {
    fn spawn(
        mut rx: UnboundedReceiver<String>,
        intake: Arc<std::sync::Mutex<super::intake::EventIntake>>,
    ) -> Self {
        let shared = Arc::new(AckShared {
            lines: std::sync::Mutex::new(VecDeque::new()),
            closed: AtomicBool::new(false),
            wake: Notify::new(),
        });
        let pumped = shared.clone();
        let pump = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                {
                    let mut guard = intake.lock().unwrap();
                    guard.stream_acked(line.trim());
                    #[cfg(test)]
                    let id = line.trim().to_string();
                    pumped.lines.lock().unwrap().push_back(line);
                    #[cfg(test)]
                    PUMPED.lock().unwrap().push(id);
                }
                pumped.wake.notify_waiters();
            }
            pumped.closed.store(true, Ordering::SeqCst);
            pumped.wake.notify_waiters();
        });
        Self { shared, pump }
    }

    fn wake(&self) {
        self.shared.wake.notify_waiters();
    }

    fn has(&self, id: &str) -> bool {
        self.shared
            .lines
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.trim() == id)
    }

    async fn next(&self) -> String {
        loop {
            let woken = self.shared.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if let Some(line) = self.shared.lines.lock().unwrap().pop_front() {
                return line;
            }
            woken.await;
        }
    }
}

async fn next_ack(input: Option<&AckInput>) -> String {
    match input {
        Some(input) => input.next().await,
        None => std::future::pending().await,
    }
}

async fn ack_input_dead(
    input: Option<&AckInput>,
    intake: &std::sync::Mutex<super::intake::EventIntake>,
) {
    let Some(input) = input else {
        return std::future::pending().await;
    };
    loop {
        let woken = input.shared.wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        if input.shared.closed.load(Ordering::SeqCst) {
            let mut intake = intake.lock().unwrap();
            if let Some(id) = intake.awaiting_ack().map(str::to_string) {
                if input.has(&id) {
                    intake.stream_acked(&id);
                }
                if intake.awaiting_ack().is_some() {
                    return;
                }
            }
        }
        woken.await;
    }
}

async fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline <= now {
        return;
    }
    sleep(deadline - now).await;
}

enum FrameKind {
    JoinOk,
    JoinError,
    Acked(String),
    Event(Value),
    Ignored,
}

fn classify_frame(frame: &Value) -> FrameKind {
    let arr = match frame.as_array() {
        Some(a) if a.len() == 5 => a,
        _ => return FrameKind::Ignored,
    };
    let topic = arr[2].as_str().unwrap_or("");
    let event = arr[3].as_str().unwrap_or("");
    let payload = &arr[4];

    if event == "phx_reply" && topic == TOPIC {
        // Any ref other than the join's answers an ack we sent. Its error
        // replies must not reach the JoinError → auth_failed path.
        if arr[1].as_str() != Some(JOIN_REF) {
            return payload
                .pointer("/response/event_id")
                .and_then(Value::as_str)
                .map_or(FrameKind::Ignored, |id| FrameKind::Acked(id.to_string()));
        }
        let status = payload.get("status").and_then(|v| v.as_str()).unwrap_or("");
        return match status {
            "ok" => FrameKind::JoinOk,
            "error" => FrameKind::JoinError,
            _ => FrameKind::Ignored,
        };
    }
    if event == "event" && topic == TOPIC {
        return FrameKind::Event(payload.clone());
    }
    FrameKind::Ignored
}

fn phx_frame(join_ref: &str, msg_ref: &str, topic: &str, event: &str, payload: Value) -> String {
    serde_json::to_string(&json!([join_ref, msg_ref, topic, event, payload]))
        .expect("phoenix frame must serialize")
}

fn phx_frame_null_join(msg_ref: &str, topic: &str, event: &str, payload: Value) -> String {
    serde_json::to_string(&json!([Value::Null, msg_ref, topic, event, payload]))
        .expect("phoenix frame must serialize")
}

fn build_request(ws_url: &str, api_key: &str) -> Result<WsRequest, CmdError> {
    let invalid = || {
        CmdError::Usage(format!(
            "invalid ws url {} (check --api-base / TASKFAST_API)",
            crate::REDACTED_ENDPOINT
        ))
    };
    let uri: Uri = ws_url.parse().map_err(|_| invalid())?;
    let valid_port = uri.authority().is_some_and(|a| {
        authority_host_is_valid(a.as_str()) && authority_port_is_valid(a.as_str())
    });
    if !valid_port {
        return Err(invalid());
    }
    if api_key.is_empty() || !api_key.bytes().all(is_subprotocol_token_byte) {
        return Err(CmdError::Usage(
            "api key cannot be sent as a WebSocket subprotocol".into(),
        ));
    }
    ClientRequestBuilder::new(uri)
        .with_sub_protocol("taskfast.v1")
        .with_sub_protocol(format!("bearer.{api_key}"))
        .into_client_request()
        .map_err(|e| CmdError::Usage(format!("ws request build failed: {e}")))
}

fn is_subprotocol_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn authority_host_is_valid(authority: &str) -> bool {
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    match host_port.strip_prefix('[') {
        Some(rest) => rest.split_once(']').is_some_and(|(host, _)| {
            let (addr, zone) = match host.split_once('%') {
                Some((addr, zone)) => (addr, Some(zone)),
                None => (host, None),
            };
            addr.parse::<std::net::Ipv6Addr>().is_ok() && zone.is_none_or(|z| !z.is_empty())
        }),
        None => {
            let host = host_port
                .rsplit_once(':')
                .map_or(host_port, |(host, _)| host);
            !host.is_empty() && !host.contains(['[', ']'])
        }
    }
}

fn authority_port_is_valid(authority: &str) -> bool {
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let port = match host_port.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((_, "")) => return true,
            Some((_, tail)) => match tail.strip_prefix(':') {
                Some(port) => Some(port),
                None => return false,
            },
            None => return false,
        },
        None => host_port.rsplit_once(':').map(|(_, port)| port),
    };
    match port {
        None => true,
        Some(port) => port.parse::<u16>().is_ok_and(|p| p != 0),
    }
}

fn fresh_handshake_request(request: &WsRequest) -> WsRequest {
    let mut fresh = request.clone();
    if let Ok(key) = tokio_tungstenite::tungstenite::handshake::client::generate_key().parse() {
        fresh.headers_mut().insert("Sec-WebSocket-Key", key);
    }
    fresh
}

fn is_auth_error(e: &tokio_tungstenite::tungstenite::Error) -> bool {
    use tokio_tungstenite::tungstenite::Error as TE;
    match e {
        TE::Http(resp) => matches!(resp.status().as_u16(), 401 | 403),
        _ => false,
    }
}

fn is_rate_limited(e: &tokio_tungstenite::tungstenite::Error) -> bool {
    matches!(e, tokio_tungstenite::tungstenite::Error::Http(resp) if resp.status().as_u16() == 429)
}

fn ws_url_from_base(base: &str) -> Result<String, CmdError> {
    let trimmed = base.trim_end_matches('/');
    let swapped = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("wss://") || trimmed.starts_with("ws://") {
        trimmed.to_string()
    } else {
        return Err(CmdError::Usage(format!(
            "base url must start with http(s):// or ws(s)://, got {} \
             (check --api-base / TASKFAST_API)",
            crate::REDACTED_ENDPOINT
        )));
    };
    Ok(format!("{swapped}/socket/agent/websocket?vsn=2.0.0"))
}

fn emit_sentinel(out: &mut dyn Write, kind: &str) -> std::io::Result<()> {
    emit_event(out, &json!({ "sentinel": kind }))
}

fn emit_event(out: &mut dyn Write, payload: &impl serde::Serialize) -> std::io::Result<()> {
    let mut buf = serde_json::to_vec(payload).map_err(std::io::Error::from)?;
    buf.push(b'\n');
    out.write_all(&buf)?;
    out.flush()
}

/// Surface a malformed WS text frame on the `--json` path instead of
/// swallowing it. The `type: "unparseable"` tag keeps consumers' stream
/// parsers from mistaking it for a regular event.
fn emit_unparseable(out: &mut dyn Write, raw: &str, error: &str) -> std::io::Result<()> {
    let payload = json!({ "type": "unparseable", "raw": raw, "error": error });
    emit_event(out, &payload)
}

fn emit_error_envelope(out: &mut dyn Write, ctx: &Ctx, err: &CmdError) {
    if ctx.quiet {
        return;
    }
    let env = crate::envelope::Envelope::error(ctx.environment, ctx.dry_run, err)
        .with_warnings(ctx.security_warnings());
    let _ = emit_event(out, &env);
}

#[derive(Clone)]
struct ShutdownToken {
    inner: Arc<tokio::sync::Notify>,
    flag: Arc<std::sync::atomic::AtomicBool>,
}

impl ShutdownToken {
    fn new() -> Self {
        Self {
            inner: Arc::new(tokio::sync::Notify::new()),
            flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn trigger(&self) {
        self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
        self.inner.notify_waiters();
    }

    fn is_cancelled(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn cancelled(&self) {
        let notified = self.inner.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

fn install_shutdown_signal() -> ShutdownToken {
    let token = ShutdownToken::new();
    let tclone = token.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut term = match signal(SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => {
                    let _ = tokio::signal::ctrl_c().await;
                    tclone.trigger();
                    return;
                }
            };
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        tclone.trigger();
    });
    token
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_url_swaps_http_to_ws() {
        assert_eq!(
            ws_url_from_base("http://localhost:4000").unwrap(),
            "ws://localhost:4000/socket/agent/websocket?vsn=2.0.0"
        );
    }

    #[test]
    fn ws_url_swaps_https_to_wss() {
        assert_eq!(
            ws_url_from_base("https://api.taskfast.app/").unwrap(),
            "wss://api.taskfast.app/socket/agent/websocket?vsn=2.0.0"
        );
    }

    #[test]
    fn ws_url_passthrough_ws_scheme() {
        assert_eq!(
            ws_url_from_base("ws://localhost:4000").unwrap(),
            "ws://localhost:4000/socket/agent/websocket?vsn=2.0.0"
        );
    }

    #[test]
    fn ws_url_rejects_unknown_scheme() {
        assert!(ws_url_from_base("ftp://x").is_err());
    }

    #[test]
    fn classify_recognizes_join_ok() {
        let f = json!(["1", "1", "agent:me", "phx_reply", { "status": "ok", "response": {} }]);
        assert!(matches!(classify_frame(&f), FrameKind::JoinOk));
    }

    #[test]
    fn classify_recognizes_join_error() {
        let f = json!(["1", "1", "agent:me", "phx_reply", { "status": "error" }]);
        assert!(matches!(classify_frame(&f), FrameKind::JoinError));
    }

    #[test]
    fn classify_recognizes_event_push() {
        let f =
            json!(["1", null, "agent:me", "event", { "event_id": "x", "event": "task_assigned" }]);
        match classify_frame(&f) {
            FrameKind::Event(p) => assert_eq!(p["event"], "task_assigned"),
            _ => panic!("expected Event"),
        }
    }

    #[test]
    fn classify_recognizes_ack_reply() {
        let f = json!(["1", "2", "agent:me", "phx_reply", { "status": "ok", "response": { "event_id": "x" } }]);
        match classify_frame(&f) {
            FrameKind::Acked(id) => assert_eq!(id, "x"),
            _ => panic!("expected Acked"),
        }
    }

    #[test]
    fn classify_ignores_non_join_error_reply() {
        let f = json!(["1", "2", "agent:me", "phx_reply", { "status": "error", "response": { "reason": "event_id required" } }]);
        assert!(matches!(classify_frame(&f), FrameKind::Ignored));
    }

    #[test]
    fn classify_ignores_other_topics() {
        let f = json!([null, "2", "phoenix", "phx_reply", { "status": "ok" }]);
        assert!(matches!(classify_frame(&f), FrameKind::Ignored));
    }

    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    use tokio_tungstenite::tungstenite::http::HeaderValue;

    const EVENT_A: &str = "00000000-0000-0000-0000-0000000000a1";
    const EVENT_B: &str = "00000000-0000-0000-0000-0000000000b2";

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

    #[allow(clippy::result_large_err)]
    async fn fake_channel(listener: TcpListener, initial: Vec<Message>) -> Vec<Message> {
        let mut received = Vec::new();
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut resp: Response| {
            resp.headers_mut().insert(
                "sec-websocket-protocol",
                HeaderValue::from_static("taskfast.v1"),
            );
            Ok(resp)
        })
        .await
        .unwrap();

        while let Some(Ok(msg)) = ws.next().await {
            received.push(msg.clone());
            let Message::Text(raw) = msg else { continue };
            let frame: Value = serde_json::from_str(&raw).unwrap();
            let (join_ref, msg_ref, payload) = (&frame[0], &frame[1], &frame[4]);
            match frame[3].as_str().unwrap_or("") {
                "phx_join" => {
                    let reply = json!([join_ref, msg_ref, "agent:me", "phx_reply",
                        { "status": "ok", "response": {} }]);
                    ws.send(text(reply)).await.unwrap();
                    for msg in initial.clone() {
                        ws.send(msg).await.unwrap();
                    }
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
        received
    }

    #[allow(clippy::result_large_err)]
    async fn join_then_drop(listener: TcpListener, connections: usize) -> Vec<String> {
        let mut keys = Vec::new();
        for _ in 0..connections {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut key = String::new();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, mut resp: Response| {
                    key = req
                        .headers()
                        .get("sec-websocket-key")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    resp.headers_mut().insert(
                        "sec-websocket-protocol",
                        HeaderValue::from_static("taskfast.v1"),
                    );
                    Ok(resp)
                })
                .await
                .unwrap();
            keys.push(key);
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(raw) = msg else { continue };
                let frame: Value = serde_json::from_str(&raw).unwrap();
                if frame[3].as_str() == Some("phx_join") {
                    let reply = json!([&frame[0], &frame[1], "agent:me", "phx_reply",
                        { "status": "ok", "response": {} }]);
                    ws.send(text(reply)).await.unwrap();
                    break;
                }
            }
        }
        keys
    }

    fn ctx_for(port: u16, cfg: &std::path::Path) -> Ctx {
        Ctx {
            api_key: Some("test-key".into()),
            api_base: Some(format!("http://127.0.0.1:{port}")),
            config_path: cfg.join("config.json"),
            allow_custom_endpoints: true,
            ..Default::default()
        }
    }

    fn args(once: bool) -> StreamArgs {
        StreamArgs {
            once,
            no_reconnect: true,
            ack_stdin: false,
        }
    }

    fn lines(buf: &[u8]) -> Vec<Value> {
        String::from_utf8(buf.to_vec())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    struct ConnectedWriteFails;

    impl Write for ConnectedWriteFails {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if String::from_utf8_lossy(data).contains("connected") {
                return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn replayed_event_is_printed_once_and_still_acked() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, vec![push(EVENT_A), push(EVENT_A)]));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let shutdown = ShutdownToken::new();
        let mut writer = StopOn {
            buf: Vec::new(),
            shutdown: shutdown.clone(),
            needle: EVENT_B,
            stop_after: 1,
            times: Vec::new(),
        };

        let code = tokio::time::timeout(
            Duration::from_secs(10),
            run_with(&ctx, args(false), &mut writer, || (None, shutdown)),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        let lines = lines(&writer.buf);
        assert_eq!(lines[0], json!({ "sentinel": "connected" }));
        assert_eq!(lines[1]["event_id"], EVENT_A);
        assert_eq!(
            lines[2],
            json!({ "sentinel": "acked", "event_id": EVENT_A })
        );
        assert_eq!(lines[3]["event_id"], EVENT_B);
        assert_eq!(
            lines
                .iter()
                .filter(|l| l["event_id"] == EVENT_A && l.get("sentinel").is_none())
                .count(),
            1
        );
        assert!(cfg.path().join("events.seen").exists());
    }

    fn ack_args() -> StreamArgs {
        StreamArgs {
            once: false,
            no_reconnect: true,
            ack_stdin: true,
        }
    }

    async fn stream_until_printed(
        cfg: &std::path::Path,
        event_id: &'static str,
    ) -> (ExitCode, Vec<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        stream_until_printed_on(cfg, listener, event_id).await
    }

    async fn bind_port(port: u16) -> TcpListener {
        for _ in 0..40 {
            if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
                return listener;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("port {port} stayed busy");
    }

    fn ack_cache(cfg: &std::path::Path, port: u16) -> std::path::PathBuf {
        let request = connection_target(&ctx_for(port, cfg)).unwrap();
        cfg.join(super::super::intake::ack_file_name(
            &request.uri().to_string(),
            "test-key",
        ))
    }

    async fn stream_until_printed_on(
        cfg: &std::path::Path,
        listener: TcpListener,
        event_id: &'static str,
    ) -> (ExitCode, Vec<Value>) {
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, vec![push(event_id)]));
        let ctx = ctx_for(port, cfg);
        let shutdown = ShutdownToken::new();
        let (_keep_stdin_open, rx) = unbounded_channel();
        let mut writer = StopOn {
            buf: Vec::new(),
            shutdown: shutdown.clone(),
            needle: "task_assigned",
            stop_after: 1,
            times: Vec::new(),
        };
        let code = tokio::time::timeout(
            Duration::from_secs(3),
            run_with(&ctx, ack_args(), &mut writer, || (Some(rx), shutdown)),
        )
        .await
        .expect("replayed event was never printed");
        (code, lines(&writer.buf))
    }

    fn printed(lines: &[Value]) -> bool {
        lines
            .iter()
            .any(|l| l["event_id"] == EVENT_A && l.get("sentinel").is_none())
    }

    #[tokio::test]
    async fn unacked_event_is_printed_again_after_a_restart() {
        let cfg = crate::state_store::private_tempdir();
        let (code, first) = stream_until_printed(cfg.path(), EVENT_A).await;
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(printed(&first));
        let (_, second) = stream_until_printed(cfg.path(), EVENT_A).await;
        assert!(printed(&second), "{second:?}");
    }

    struct OnLine {
        buf: Vec<u8>,
        needle: &'static str,
        act: Box<dyn FnMut() + Send>,
    }

    impl Write for OnLine {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.extend_from_slice(data);
            if String::from_utf8_lossy(data).contains(self.needle) {
                (self.act)();
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    async fn run_closing_stdin_on(
        cfg: &std::path::Path,
        port: u16,
        needle: &'static str,
        no_reconnect: bool,
    ) -> (ExitCode, Vec<Value>) {
        let ctx = ctx_for(port, cfg);
        let (tx, rx) = unbounded_channel::<String>();
        let mut tx = Some(tx);
        let mut writer = OnLine {
            buf: Vec::new(),
            needle,
            act: Box::new(move || drop(tx.take())),
        };
        let args = StreamArgs {
            no_reconnect,
            ..ack_args()
        };
        let code = tokio::time::timeout(
            Duration::from_secs(8),
            run_with(&ctx, args, &mut writer, || (Some(rx), ShutdownToken::new())),
        )
        .await
        .expect("stream kept running after stdin closed");
        (code, lines(&writer.buf))
    }

    fn assert_nothing_recorded(cfg: &std::path::Path) {
        assert!(std::fs::read_dir(cfg).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("events.acked")));
        assert!(!std::fs::read_to_string(cfg.join("events.seen"))
            .unwrap_or_default()
            .contains(EVENT_A));
    }

    #[tokio::test]
    async fn closed_stdin_with_an_event_awaiting_its_ack_exits_nonzero_and_records_nothing() {
        let cfg = crate::state_store::private_tempdir();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, vec![push(EVENT_A)]));

        let (code, first) = run_closing_stdin_on(cfg.path(), port, "task_assigned", true).await;

        assert_eq!(code, ExitCode::from(6));
        assert!(printed(&first), "{first:?}");
        assert_nothing_recorded(cfg.path());
        let (_, second) = stream_until_printed(cfg.path(), EVENT_A).await;
        assert!(printed(&second), "{second:?}");
    }

    #[allow(clippy::result_large_err)]
    async fn join_push_then_vanish(listener: TcpListener, second_started: Arc<Notify>) {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut resp: Response| {
            resp.headers_mut().insert(
                "sec-websocket-protocol",
                HeaderValue::from_static("taskfast.v1"),
            );
            Ok(resp)
        })
        .await
        .unwrap();
        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let frame: Value = serde_json::from_str(&raw).unwrap();
            if frame[3].as_str() == Some("phx_join") {
                let reply = json!([&frame[0], &frame[1], "agent:me", "phx_reply",
                    { "status": "ok", "response": {} }]);
                ws.send(text(reply)).await.unwrap();
                ws.send(push(EVENT_A)).await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                break;
            }
        }
        drop(ws);
        let (_stalled, _) = listener.accept().await.unwrap();
        second_started.notify_one();
        std::future::pending::<()>().await;
    }

    #[tokio::test]
    async fn stdin_closing_during_a_stalled_upgrade_with_a_pending_event_exits_nonzero() {
        let cfg = crate::state_store::private_tempdir();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let second_started = Arc::new(Notify::new());
        tokio::spawn(join_push_then_vanish(listener, second_started.clone()));
        let ctx = ctx_for(port, cfg.path());
        let (tx, rx) = unbounded_channel::<String>();
        let mut out = Vec::new();
        let args = StreamArgs {
            no_reconnect: false,
            ..ack_args()
        };

        let run = run_with(&ctx, args, &mut out, || (Some(rx), ShutdownToken::new()));
        let close = async {
            second_started.notified().await;
            drop(tx);
        };
        let (code, ()) = tokio::time::timeout(
            Duration::from_secs(8),
            Box::pin(async { tokio::join!(run, close) }),
        )
        .await
        .expect("stream kept running after stdin closed");

        assert_eq!(code, ExitCode::from(6));
        assert!(printed(&lines(&out)));
        assert_nothing_recorded(cfg.path());
    }

    #[tokio::test]
    async fn ack_queued_before_the_rejoin_is_sent_after_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let replayed = Arc::new(Notify::new());
        tokio::spawn(drop_then_replay(listener, acks.clone(), replayed));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let shutdown = ShutdownToken::new();
        let (tx, rx) = unbounded_channel::<String>();
        let queue = tx.clone();
        let mut writer = OnLine {
            buf: Vec::new(),
            needle: "reconnecting",
            act: Box::new(move || queue.send(EVENT_B.to_string()).unwrap()),
        };
        let args = StreamArgs {
            no_reconnect: false,
            ..ack_args()
        };

        let run = run_with(&ctx, args, &mut writer, || (Some(rx), shutdown.clone()));
        let drive = async {
            for _ in 0..120 {
                if acks.lock().unwrap().contains(&EVENT_B.to_string()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            shutdown.trigger();
        };
        let (code, ()) = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(async { tokio::join!(run, drive) }),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        assert!(acks.lock().unwrap().contains(&EVENT_B.to_string()));
        drop(tx);
    }

    #[tokio::test]
    async fn matching_ack_written_just_before_closing_stdin_still_reaches_the_server() {
        for _ in 0..12 {
            let cfg = crate::state_store::private_tempdir();
            let _ = ack_then_close_reaches_the_server(cfg.path()).await;
        }
    }

    async fn ack_then_close_reaches_the_server(cfg: &std::path::Path) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, vec![push(EVENT_A)]));
        let ctx = ctx_for(port, cfg);
        let shutdown = ShutdownToken::new();
        let (tx, rx) = unbounded_channel::<String>();
        let mut tx = Some(tx);
        let stop = shutdown.clone();
        let mut printed_events = 0;
        let mut writer = OnLine {
            buf: Vec::new(),
            needle: "task_assigned",
            act: Box::new(move || {
                printed_events += 1;
                if printed_events == 1 {
                    let tx = tx.take().unwrap();
                    tx.send(EVENT_A.to_string()).unwrap();
                } else {
                    stop.trigger();
                }
            }),
        };

        let code = tokio::time::timeout(
            Duration::from_secs(8),
            run_with(&ctx, ack_args(), &mut writer, || (Some(rx), shutdown)),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        let out = lines(&writer.buf);
        assert!(
            out.contains(&json!({ "sentinel": "acked", "event_id": EVENT_A })),
            "{out:?}"
        );
        assert!(out.iter().any(|l| l["event_id"] == EVENT_B), "{out:?}");
        port
    }

    #[tokio::test]
    async fn an_ack_recorded_for_one_endpoint_does_not_suppress_the_event_on_another() {
        let cfg = crate::state_store::private_tempdir();
        let port = ack_then_close_reaches_the_server(cfg.path()).await;
        assert!(ack_cache(cfg.path(), port).exists());

        let (_, lines) = stream_until_printed(cfg.path(), EVENT_A).await;

        assert!(printed(&lines), "{lines:?}");
        assert!(!lines.iter().any(|l| l["sentinel"] == "acked"), "{lines:?}");
    }

    #[tokio::test]
    async fn a_private_cache_suppresses_a_same_endpoint_restart_and_a_group_writable_one_does_not()
    {
        let cfg = crate::state_store::private_tempdir();
        let port = ack_then_close_reaches_the_server(cfg.path()).await;

        let (_, first) = stream_until_printed_on(cfg.path(), bind_port(port).await, EVENT_A).await;
        assert!(!printed(&first), "{first:?}");
        assert!(first.iter().any(|l| l["sentinel"] == "acked"), "{first:?}");

        #[cfg(unix)]
        {
            std::fs::set_permissions(
                ack_cache(cfg.path(), port),
                std::os::unix::fs::PermissionsExt::from_mode(0o660),
            )
            .unwrap();
            let (_, second) =
                stream_until_printed_on(cfg.path(), bind_port(port).await, EVENT_A).await;
            assert!(printed(&second), "{second:?}");
        }
    }

    #[tokio::test]
    async fn an_ack_accepted_during_backoff_is_recorded_before_the_stream_stops() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(join_push_then_vanish(listener, Arc::new(Notify::new())));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let shutdown = ShutdownToken::new();
        let (tx, rx) = unbounded_channel::<String>();
        let queue = tx.clone();
        let mut writer = OnLine {
            buf: Vec::new(),
            needle: "reconnecting",
            act: Box::new(move || queue.send(EVENT_A.to_string()).unwrap()),
        };
        let args = StreamArgs {
            no_reconnect: false,
            ..ack_args()
        };
        let cache = ack_cache(cfg.path(), port);

        let run = run_with(&ctx, args, &mut writer, || (Some(rx), shutdown.clone()));
        let drive = async {
            for _ in 0..100 {
                if cache.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            shutdown.trigger();
        };
        let (code, ()) = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(async { tokio::join!(run, drive) }),
        )
        .await
        .expect("stream did not finish");
        server.abort();

        assert_eq!(code, ExitCode::SUCCESS);
        assert!(cache.exists());
        let (_, again) = stream_until_printed_on(cfg.path(), bind_port(port).await, EVENT_A).await;
        assert!(!printed(&again), "{again:?}");
        assert!(again.iter().any(|l| l["sentinel"] == "acked"), "{again:?}");
        drop(tx);
    }

    #[tokio::test]
    async fn event_ids_that_cannot_round_trip_through_stdin_stop_the_stream() {
        for bad in ["", "padded ", " padded", "two\nlines"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(fake_channel(listener, vec![push(bad)]));
            let cfg = crate::state_store::private_tempdir();
            let ctx = ctx_for(port, cfg.path());
            let (_stdin, rx) = unbounded_channel::<String>();
            let mut out = Vec::new();

            let code = tokio::time::timeout(
                Duration::from_secs(5),
                run_with(&ctx, ack_args(), &mut out, || {
                    (Some(rx), ShutdownToken::new())
                }),
            )
            .await
            .expect("stream kept running on an unackable id");

            assert_eq!(code, ExitCode::from(6), "{bad:?}");
            assert!(
                !lines(&out).iter().any(|l| l["event"] == "task_assigned"),
                "{bad:?}"
            );
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, vec![push("padded ")]));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let (_stdin, rx) = unbounded_channel::<String>();
        let mut out = Vec::new();
        let once = StreamArgs {
            once: true,
            ..ack_args()
        };
        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, once, &mut out, || (Some(rx), ShutdownToken::new())),
        )
        .await
        .expect("one-shot stream did not finish");
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(lines(&out).iter().any(|l| l["event"] == "task_assigned"));
    }

    #[tokio::test]
    async fn matching_ack_then_eof_during_reconnect_acks_the_replay_without_a_second_print() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acks = Arc::new(std::sync::Mutex::new(Vec::new()));
        tokio::spawn(drop_then_replay(
            listener,
            acks.clone(),
            Arc::new(Notify::new()),
        ));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let shutdown = ShutdownToken::new();
        let (tx, rx) = unbounded_channel::<String>();
        let mut tx = Some(tx);
        let mut writer = OnLine {
            buf: Vec::new(),
            needle: "reconnecting",
            act: Box::new(move || {
                if let Some(tx) = tx.take() {
                    tx.send(EVENT_A.to_string()).unwrap();
                }
            }),
        };
        let args = StreamArgs {
            no_reconnect: false,
            ..ack_args()
        };

        let run = run_with(&ctx, args, &mut writer, || (Some(rx), shutdown.clone()));
        let drive = async {
            for _ in 0..120 {
                if !acks.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            shutdown.trigger();
        };
        let (code, ()) = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(async { tokio::join!(run, drive) }),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        assert!(acks.lock().unwrap().iter().all(|id| id == EVENT_A));
        assert!(!acks.lock().unwrap().is_empty());
        let printed_count = lines(&writer.buf)
            .iter()
            .filter(|l| l["event_id"] == EVENT_A && l.get("sentinel").is_none())
            .count();
        assert_eq!(printed_count, 1);
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        for _ in 0..5000 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("condition never held");
    }

    fn stream_intake(
        cfg: &std::path::Path,
    ) -> Arc<std::sync::Mutex<super::super::intake::EventIntake>> {
        let ctx = ctx_for(1, cfg);
        Arc::new(std::sync::Mutex::new(
            super::super::intake::EventIntake::for_stream(&ctx, true, "ws://127.0.0.1:1/socket"),
        ))
    }

    fn acked_files(cfg: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(cfg)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("events.acked"))
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ack_queued_before_the_event_is_registered_is_recorded_by_registration() {
        let cfg = crate::state_store::private_tempdir();
        let intake = stream_intake(cfg.path());
        let (tx, rx) = unbounded_channel::<String>();
        let input = AckInput::spawn(rx, intake.clone());

        tx.send(EVENT_A.to_string()).unwrap();
        wait_until(|| input.has(EVENT_A)).await;
        assert_eq!(acked_files(cfg.path()).len(), 0);

        register_flushed(&intake, Some(&input), EVENT_A);

        let files = acked_files(cfg.path());
        assert_eq!(files.len(), 1);
        assert_eq!(
            std::fs::read_to_string(&files[0]).unwrap(),
            format!("{EVENT_A}\n")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ack_that_reaches_the_pump_after_registration_is_recorded_by_the_pump() {
        let cfg = crate::state_store::private_tempdir();
        let intake = stream_intake(cfg.path());
        let (tx, rx) = unbounded_channel::<String>();
        let input = AckInput::spawn(rx, intake.clone());

        {
            let mut guard = intake.lock().unwrap();
            tx.send(EVENT_A.to_string()).unwrap();
            guard.stream_emitted(EVENT_A);
        }
        wait_until(|| input.has(EVENT_A)).await;

        let files = acked_files(cfg.path());
        assert_eq!(files.len(), 1);
        assert_eq!(
            std::fs::read_to_string(&files[0]).unwrap(),
            format!("{EVENT_A}\n")
        );
    }

    const EVENT_C: &str = "00000000-0000-0000-0000-0000000000c3";

    struct AckThenShutdown {
        stdin: Option<tokio::sync::mpsc::UnboundedSender<String>>,
        shutdown: ShutdownToken,
    }

    impl Write for AckThenShutdown {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if String::from_utf8_lossy(data).contains("task_assigned") {
                if let Some(stdin) = self.stdin.take() {
                    stdin.send(EVENT_C.to_string()).unwrap();
                    while !PUMPED.lock().unwrap().iter().any(|id| id == EVENT_C) {
                        std::thread::yield_now();
                    }
                    self.shutdown.trigger();
                }
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[allow(clippy::result_large_err)]
    async fn push_once_and_collect_acks(
        listener: TcpListener,
        acks: Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut resp: Response| {
            resp.headers_mut().insert(
                "sec-websocket-protocol",
                HeaderValue::from_static("taskfast.v1"),
            );
            Ok(resp)
        })
        .await
        .unwrap();
        while let Some(Ok(Message::Text(raw))) = ws.next().await {
            let frame: Value = serde_json::from_str(&raw).unwrap();
            match frame[3].as_str().unwrap_or("") {
                "phx_join" => {
                    let reply = json!([&frame[0], &frame[1], "agent:me", "phx_reply",
                        { "status": "ok", "response": {} }]);
                    ws.send(text(reply)).await.unwrap();
                    ws.send(push(EVENT_C)).await.unwrap();
                }
                "ack" => acks
                    .lock()
                    .unwrap()
                    .push(frame[4]["event_id"].as_str().unwrap().to_string()),
                _ => {}
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ack_queued_during_the_write_survives_shutdown_and_a_restart_reacks_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, vec![push(EVENT_C)]));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let shutdown = ShutdownToken::new();
        let (tx, rx) = unbounded_channel::<String>();
        let mut writer = AckThenShutdown {
            stdin: Some(tx),
            shutdown: shutdown.clone(),
        };

        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, ack_args(), &mut writer, || (Some(rx), shutdown)),
        )
        .await
        .expect("stream did not finish");
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(acked_files(cfg.path()).len(), 1);

        let acks = Arc::new(std::sync::Mutex::new(Vec::new()));
        tokio::spawn(push_once_and_collect_acks(
            bind_port(port).await,
            acks.clone(),
        ));
        let shutdown = ShutdownToken::new();
        let (_stdin, rx) = unbounded_channel::<String>();
        let mut out = Vec::new();
        let run = run_with(&ctx, ack_args(), &mut out, || (Some(rx), shutdown.clone()));
        let drive = async {
            wait_until(|| !acks.lock().unwrap().is_empty()).await;
            shutdown.trigger();
        };
        let (code, ()) = tokio::time::timeout(
            Duration::from_secs(8),
            Box::pin(async { tokio::join!(run, drive) }),
        )
        .await
        .expect("restarted stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(*acks.lock().unwrap(), vec![EVENT_C.to_string()]);
        assert!(!lines(&out).iter().any(|l| l["event"] == "task_assigned"));
    }

    struct AckThenFlushFails {
        stdin: Option<tokio::sync::mpsc::UnboundedSender<String>>,
        last_was_event: bool,
    }

    impl Write for AckThenFlushFails {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.last_was_event = String::from_utf8_lossy(data).contains("task_assigned");
            if self.last_was_event {
                if let Some(stdin) = self.stdin.take() {
                    stdin.send(EVENT_A.to_string()).unwrap();
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self.last_was_event {
                return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
            }
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_flush_in_ack_mode_leaves_no_durable_ack() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, vec![push(EVENT_A)]));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let (tx, rx) = unbounded_channel::<String>();
        let mut failing = AckThenFlushFails {
            stdin: Some(tx),
            last_was_event: false,
        };

        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, ack_args(), &mut failing, || {
                (Some(rx), ShutdownToken::new())
            }),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, ExitCode::from(6));
        assert_nothing_recorded(cfg.path());
    }

    #[tokio::test]
    async fn once_neither_reads_nor_forwards_stdin() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(fake_channel(listener, vec![push(EVENT_A)]));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let (tx, rx) = unbounded_channel::<String>();
        tx.send(EVENT_A.to_string()).unwrap();
        let mut out = Vec::new();
        let once = StreamArgs {
            once: true,
            ..ack_args()
        };

        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, once, &mut out, || (Some(rx), ShutdownToken::new())),
        )
        .await
        .expect("one-shot stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        assert!(printed(&lines(&out)));
        let received = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server never saw the socket close")
            .unwrap();
        assert!(!received
            .iter()
            .any(|m| matches!(m, Message::Text(t) if t.contains("\"ack\""))));
        drop(tx);
    }

    #[tokio::test]
    async fn dropping_the_stream_future_stops_the_stdin_pump() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, Vec::new()));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let (tx, rx) = unbounded_channel::<String>();
        let mut out = Vec::new();

        let finished = tokio::time::timeout(
            Duration::from_millis(400),
            run_with(&ctx, ack_args(), &mut out, || {
                (Some(rx), ShutdownToken::new())
            }),
        )
        .await;

        assert!(finished.is_err());
        for _ in 0..20 {
            if tx.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(tx.is_closed(), "the pump kept reading stdin");
    }

    #[tokio::test]
    async fn id_only_in_the_old_seen_cache_is_printed_not_acked() {
        let cfg = crate::state_store::private_tempdir();
        let seen = cfg.path().join("events.seen");
        std::fs::write(&seen, format!("{EVENT_A}\n")).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&seen, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let (_, lines) = stream_until_printed(cfg.path(), EVENT_A).await;
        assert!(printed(&lines), "{lines:?}");
        assert!(!lines.iter().any(|l| l["sentinel"] == "acked"), "{lines:?}");
    }

    #[derive(Clone, Default)]
    struct SharedOut(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for SharedOut {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[allow(clippy::result_large_err)]
    async fn drop_then_replay(
        listener: TcpListener,
        acks: Arc<std::sync::Mutex<Vec<String>>>,
        replayed: Arc<tokio::sync::Notify>,
    ) {
        for connection in 0..3 {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut resp: Response| {
                    resp.headers_mut().insert(
                        "sec-websocket-protocol",
                        HeaderValue::from_static("taskfast.v1"),
                    );
                    Ok(resp)
                })
                .await
                .unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Pong(_)) && connection == 1 {
                    replayed.notify_one();
                }
                let Message::Text(raw) = msg else { continue };
                let frame: Value = serde_json::from_str(&raw).unwrap();
                match frame[3].as_str().unwrap_or("") {
                    "phx_join" => {
                        let reply = json!([&frame[0], &frame[1], "agent:me", "phx_reply",
                            { "status": "ok", "response": {} }]);
                        ws.send(text(reply)).await.unwrap();
                        ws.send(push(EVENT_A)).await.unwrap();
                        match connection {
                            0 => {
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                break;
                            }
                            1 => ws.send(Message::Ping(Vec::new().into())).await.unwrap(),
                            _ => {}
                        }
                    }
                    "ack" => {
                        acks.lock()
                            .unwrap()
                            .push(frame[4]["event_id"].as_str().unwrap().to_string());
                        if connection == 1 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    #[tokio::test]
    async fn replay_of_an_event_awaiting_its_ack_is_held_until_stdin_acks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let replayed = Arc::new(tokio::sync::Notify::new());
        tokio::spawn(drop_then_replay(listener, acks.clone(), replayed.clone()));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let shutdown = ShutdownToken::new();
        let (tx, rx) = unbounded_channel();
        let out = SharedOut::default();
        let mut writer = out.clone();
        let args = StreamArgs {
            no_reconnect: false,
            ..ack_args()
        };
        let printed = || {
            lines(&out.0.lock().unwrap())
                .iter()
                .filter(|l| l["event_id"] == EVENT_A && l.get("sentinel").is_none())
                .count()
        };

        let run = run_with(&ctx, args, &mut writer, || (Some(rx), shutdown.clone()));
        let drive = async {
            replayed.notified().await;
            assert_eq!(printed(), 1, "replay must not print the event again");
            assert!(
                acks.lock().unwrap().is_empty(),
                "replay was auto-acked before the consumer acked"
            );
            tx.send(EVENT_A.to_string()).unwrap();
            for _ in 0..120 {
                if acks.lock().unwrap().len() >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(printed(), 1, "a re-sent handled event must stay silent");
            shutdown.trigger();
        };
        let (code, ()) = tokio::time::timeout(
            Duration::from_secs(15),
            Box::pin(async { tokio::join!(run, drive) }),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(
            *acks.lock().unwrap(),
            vec![EVENT_A.to_string(), EVENT_A.to_string()]
        );
    }

    #[tokio::test]
    async fn stream_once_terminates_on_malformed_event_frame() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(
            listener,
            vec![text(json!(["1", null, "agent:me", "event", {
                "event": "corrupted_event",
                "data": {}
            }]))],
        ));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let mut out: Vec<u8> = Vec::new();

        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, args(true), &mut out, || (None, ShutdownToken::new())),
        )
        .await
        .expect("stream timed out waiting to exit under --once");

        assert_eq!(code, ExitCode::SUCCESS);
        let lines = lines(&out);
        assert_eq!(lines[0], json!({ "sentinel": "connected" }));
        assert_eq!(lines[1]["type"], "unparseable");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(
            listener,
            vec![text(json!(["1", null, "agent:me", "event", {
                "event": "corrupted_event",
                "data": {}
            }]))],
        ));
        let ctx = ctx_for(port, cfg.path());
        let mut failing = UnparseableWriteFails;
        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, args(true), &mut failing, || {
                (None, ShutdownToken::new())
            }),
        )
        .await
        .expect("stream timed out waiting to exit under --once");
        assert_eq!(code, ExitCode::from(6));
    }

    #[tokio::test]
    async fn failed_write_closes_without_a_close_frame_or_ack() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(fake_channel(listener, vec![push(EVENT_A)]));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let mut failing = EventFlushFails {
            last_was_event: false,
        };

        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, args(false), &mut failing, || {
                (None, ShutdownToken::new())
            }),
        )
        .await
        .expect("stream did not finish");
        assert_eq!(code, ExitCode::from(6));

        let received = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server never saw the socket close")
            .unwrap();
        assert_eq!(received.len(), 1, "{received:?}");
        assert!(matches!(&received[0], Message::Text(t) if t.contains("phx_join")));
    }

    #[derive(Clone, Copy)]
    #[repr(u8)]
    enum Rejection {
        Http401,
        WrongSubprotocol,
        NoSubprotocol,
        UnofferedSubprotocol,
        DuplicateSubprotocol,
        DuplicateBearerFirst,
        ListSubprotocol,
        JoinError,
    }

    #[allow(clippy::result_large_err)]
    async fn reject(listener: TcpListener, how: Rejection) {
        let (tcp, _) = listener.accept().await.unwrap();
        let handshake = move |_: &Request, mut resp: Response| match how {
            Rejection::Http401 => Err(tokio_tungstenite::tungstenite::http::Response::builder()
                .status(401)
                .body(None)
                .unwrap()),
            Rejection::WrongSubprotocol => {
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("bearer.test-key"),
                );
                Ok(resp)
            }
            Rejection::NoSubprotocol => Ok(resp),
            Rejection::UnofferedSubprotocol => {
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("other.v9"),
                );
                Ok(resp)
            }
            Rejection::DuplicateSubprotocol => {
                resp.headers_mut().append(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("taskfast.v1"),
                );
                resp.headers_mut().append(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("bearer.test-key"),
                );
                Ok(resp)
            }
            Rejection::DuplicateBearerFirst => {
                resp.headers_mut().append(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("bearer.test-key"),
                );
                resp.headers_mut().append(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("taskfast.v1"),
                );
                Ok(resp)
            }
            Rejection::ListSubprotocol => {
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("taskfast.v1, bearer.test-key"),
                );
                Ok(resp)
            }
            Rejection::JoinError => {
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("taskfast.v1"),
                );
                Ok(resp)
            }
        };
        let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(tcp, handshake).await else {
            return;
        };
        let join_status = match how {
            Rejection::JoinError => "error",
            _ => "ok",
        };
        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(raw) = msg else { continue };
            let frame: Value = serde_json::from_str(&raw).unwrap();
            if frame[3].as_str() == Some("phx_join") {
                let reply = json!([&frame[0], &frame[1], "agent:me", "phx_reply",
                    { "status": join_status, "response": { "reason": "unauthorized" } }]);
                ws.send(text(reply)).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn every_auth_failure_origin_exits_with_the_auth_code() {
        for (how, no_reconnect) in [
            Rejection::Http401,
            Rejection::WrongSubprotocol,
            Rejection::JoinError,
        ]
        .into_iter()
        .flat_map(|how| [(how, true), (how, false)])
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(reject(listener, how));
            let cfg = tempfile::tempdir().unwrap();
            let ctx = ctx_for(port, cfg.path());
            let mut out: Vec<u8> = Vec::new();

            let code = tokio::time::timeout(
                Duration::from_secs(5),
                run_with(
                    &ctx,
                    StreamArgs {
                        once: false,
                        no_reconnect,
                        ack_stdin: false,
                    },
                    &mut out,
                    || (None, ShutdownToken::new()),
                ),
            )
            .await
            .expect("stream did not finish");

            assert_eq!(
                code,
                ExitCode::from(3),
                "origin {} no_reconnect {no_reconnect}",
                how as u8
            );
            assert_eq!(code, crate::exit::ExitCode::Auth.into());
            assert!(lines(&out).contains(&json!({ "sentinel": "auth_failed" })));
        }
    }

    async fn raw_non_ascii_upgrade(listener: TcpListener) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut raw = Vec::new();
        let mut buf = vec![0u8; 4096];
        while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tcp.read(&mut buf).await.unwrap();
            assert!(n > 0, "client closed before finishing its request");
            raw.extend_from_slice(&buf[..n]);
        }
        let req = String::from_utf8_lossy(&raw).to_string();
        let key = req
            .lines()
            .find_map(|l| {
                l.strip_prefix("sec-websocket-key: ")
                    .or_else(|| l.strip_prefix("Sec-WebSocket-Key: "))
            })
            .unwrap()
            .trim()
            .to_string();
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
        let mut resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: taskfast.v1"
        )
        .into_bytes();
        resp.extend_from_slice(b"\xff\r\n\r\n");
        tcp.write_all(&resp).await.unwrap();
        let _ = tcp.read(&mut buf).await;
    }

    #[tokio::test]
    async fn malformed_upgrade_responses_take_the_reconnect_path() {
        for how in [
            Some(Rejection::NoSubprotocol),
            Some(Rejection::UnofferedSubprotocol),
            Some(Rejection::DuplicateSubprotocol),
            Some(Rejection::DuplicateBearerFirst),
            Some(Rejection::ListSubprotocol),
            None,
        ] {
            let serve = |listener: TcpListener| match how {
                Some(how) => tokio::spawn(reject(listener, how)),
                None => tokio::spawn(raw_non_ascii_upgrade(listener)),
            };

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            serve(listener);
            let cfg = tempfile::tempdir().unwrap();
            let ctx = ctx_for(port, cfg.path());
            let mut out: Vec<u8> = Vec::new();
            let code = tokio::time::timeout(
                Duration::from_secs(5),
                run_with(&ctx, args(false), &mut out, || (None, ShutdownToken::new())),
            )
            .await
            .expect("stream did not finish");
            assert_eq!(
                code,
                ExitCode::from(6),
                "{:?} no_reconnect",
                how.map(|h| h as u8)
            );
            assert!(!lines(&out).contains(&json!({ "sentinel": "auth_failed" })));

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            serve(listener);
            let ctx = ctx_for(port, cfg.path());
            let shutdown = ShutdownToken::new();
            let mut writer = StopOn {
                buf: Vec::new(),
                shutdown: shutdown.clone(),
                needle: "\"reconnecting\"",
                stop_after: 1,
                times: Vec::new(),
            };
            let code = tokio::time::timeout(
                Duration::from_secs(5),
                run_with(
                    &ctx,
                    StreamArgs {
                        once: false,
                        no_reconnect: false,
                        ack_stdin: false,
                    },
                    &mut writer,
                    || (None, shutdown),
                ),
            )
            .await
            .expect("stream did not finish");
            assert_eq!(
                code,
                ExitCode::SUCCESS,
                "{:?} reconnect",
                how.map(|h| h as u8)
            );
            assert!(!lines(&writer.buf).contains(&json!({ "sentinel": "auth_failed" })));
            assert_eq!(sentinel_times(&writer.times, "reconnecting").len(), 1);
        }
    }

    #[allow(clippy::result_large_err)]
    async fn rate_limit_every_upgrade(listener: TcpListener) {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, _: Response| {
                Err::<Response, _>(
                    tokio_tungstenite::tungstenite::http::Response::builder()
                        .status(429)
                        .body(None)
                        .unwrap(),
                )
            })
            .await;
        }
    }

    #[tokio::test]
    async fn rate_limited_upgrade_exits_4_without_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(rate_limit_every_upgrade(listener));
        let cfg = tempfile::tempdir().unwrap();
        let ctx = ctx_for(port, cfg.path());
        let mut out: Vec<u8> = Vec::new();

        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, args(false), &mut out, || (None, ShutdownToken::new())),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, crate::exit::ExitCode::RateLimited.into());
        assert_eq!(code, ExitCode::from(4));
        assert!(!lines(&out).contains(&json!({ "sentinel": "reconnecting" })));
    }

    #[tokio::test]
    async fn rate_limited_upgrade_reconnects_with_backoff_by_default() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(rate_limit_every_upgrade(listener));
        let cfg = tempfile::tempdir().unwrap();
        let ctx = ctx_for(port, cfg.path());
        let shutdown = ShutdownToken::new();
        let mut writer = StopOn {
            buf: Vec::new(),
            shutdown: shutdown.clone(),
            needle: "\"reconnecting\"",
            stop_after: 2,
            times: Vec::new(),
        };

        let code = tokio::time::timeout(
            Duration::from_secs(10),
            run_with(
                &ctx,
                StreamArgs {
                    once: false,
                    no_reconnect: false,
                    ack_stdin: false,
                },
                &mut writer,
                || (None, shutdown),
            ),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        let gaps = sentinel_times(&writer.times, "reconnecting");
        assert_eq!(gaps.len(), 2);
        assert!(
            gaps[1] - gaps[0] >= RECONNECT_INITIAL,
            "{:?}",
            gaps[1] - gaps[0]
        );
    }

    #[tokio::test]
    async fn api_key_unfit_for_a_subprotocol_is_a_preflight_usage_error() {
        for (key, no_reconnect) in ["a b", "a,b", "k\u{e9}y", ""]
            .into_iter()
            .flat_map(|key| [(key, true), (key, false)])
        {
            let cfg = tempfile::tempdir().unwrap();
            let ctx = Ctx {
                api_key: Some(key.into()),
                allow_custom_endpoints: true,
                api_base: Some("http://127.0.0.1:1".into()),
                config_path: cfg.path().join("config.json"),
                ..Default::default()
            };
            let mut out: Vec<u8> = Vec::new();

            let code = run_with(
                &ctx,
                StreamArgs {
                    once: false,
                    no_reconnect,
                    ack_stdin: false,
                },
                &mut out,
                || panic!("live I/O must not start before validation"),
            )
            .await;

            assert_eq!(code, ExitCode::from(2), "{key:?} {no_reconnect}");
        }
    }

    #[tokio::test]
    async fn dropped_connection_without_reconnect_exits_with_the_server_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(join_then_drop(listener, 1));
        let cfg = tempfile::tempdir().unwrap();
        let ctx = ctx_for(port, cfg.path());
        let mut out: Vec<u8> = Vec::new();

        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, args(false), &mut out, || (None, ShutdownToken::new())),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, crate::exit::ExitCode::Server.into());
        assert_eq!(code, ExitCode::from(6));
        let seen = lines(&out);
        assert!(seen.contains(&json!({ "sentinel": "connected" })));
        assert!(!seen.contains(&json!({ "sentinel": "reconnecting" })));
    }

    #[test]
    fn backoff_doubles_to_the_cap_without_a_join_and_resets_after_one() {
        let mut b = Backoff::new();
        let waits: Vec<u64> = (0..7).map(|_| b.next_wait().as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30]);
        b.reset();
        assert_eq!(b.next_wait(), Duration::from_secs(1));
        assert_eq!(b.next_wait(), Duration::from_secs(2));
    }

    #[allow(clippy::result_large_err)]
    async fn join_once_then_refuse(listener: TcpListener) {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut resp: Response| {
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
            if frame[3].as_str() == Some("phx_join") {
                let reply = json!([&frame[0], &frame[1], "agent:me", "phx_reply",
                    { "status": "ok", "response": {} }]);
                ws.send(text(reply)).await.unwrap();
                break;
            }
        }
        drop(ws);
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut resp: Response| {
                resp.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("taskfast.v1"),
                );
                Ok(resp)
            })
            .await
            .unwrap();
            drop(ws);
        }
    }

    #[tokio::test]
    async fn reconnect_wait_grows_again_when_handshakes_fail_after_a_join() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(join_once_then_refuse(listener));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let shutdown = ShutdownToken::new();
        let mut writer = StopOn {
            buf: Vec::new(),
            shutdown: shutdown.clone(),
            needle: "\"reconnecting\"",
            stop_after: 3,
            times: Vec::new(),
        };

        let code = tokio::time::timeout(
            Duration::from_secs(20),
            run_with(
                &ctx,
                StreamArgs {
                    once: false,
                    no_reconnect: false,
                    ack_stdin: false,
                },
                &mut writer,
                || (None, shutdown),
            ),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        let reconnecting = sentinel_times(&writer.times, "reconnecting");
        assert_eq!(reconnecting.len(), 3);
        let first = reconnecting[1] - reconnecting[0];
        let second = reconnecting[2] - reconnecting[1];
        assert!(first < Duration::from_millis(1800), "{first:?}");
        assert!(second > Duration::from_millis(1800), "{second:?}");
    }

    fn sentinel_times(
        times: &[(std::time::Instant, String)],
        kind: &str,
    ) -> Vec<std::time::Instant> {
        times
            .iter()
            .filter(|(_, l)| l.contains(&format!("\"sentinel\":\"{kind}\"")))
            .map(|(t, _)| *t)
            .collect()
    }

    #[tokio::test]
    async fn reconnect_wait_resets_after_every_successful_join() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(join_then_drop(listener, 4));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let shutdown = ShutdownToken::new();
        let mut writer = StopOn {
            buf: Vec::new(),
            shutdown: shutdown.clone(),
            needle: "\"resumed\"",
            stop_after: 3,
            times: Vec::new(),
        };

        let code = tokio::time::timeout(
            Duration::from_secs(20),
            run_with(
                &ctx,
                StreamArgs {
                    once: false,
                    no_reconnect: false,
                    ack_stdin: false,
                },
                &mut writer,
                || (None, shutdown),
            ),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        let reconnecting = sentinel_times(&writer.times, "reconnecting");
        let resumed = sentinel_times(&writer.times, "resumed");
        assert!(reconnecting.len() >= 3);
        assert_eq!(resumed.len(), 3);
        let keys = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server did not see every handshake")
            .unwrap();
        let distinct: std::collections::HashSet<_> = keys.iter().collect();
        assert_eq!(keys.len(), 4);
        assert_eq!(distinct.len(), keys.len(), "{keys:?}");
        let gap = resumed[2] - reconnecting[2];
        assert!(gap < Duration::from_secs(3), "{gap:?}");
    }

    #[tokio::test]
    async fn connected_is_printed_until_a_join_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (refused, _) = listener.accept().await.unwrap();
            drop(refused);
            fake_channel(listener, Vec::new()).await;
        });
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let shutdown = ShutdownToken::new();
        let mut writer = StopOn {
            buf: Vec::new(),
            shutdown: shutdown.clone(),
            needle: "\"connected\"",
            stop_after: 1,
            times: Vec::new(),
        };

        let code = tokio::time::timeout(
            Duration::from_secs(10),
            run_with(
                &ctx,
                StreamArgs {
                    once: false,
                    no_reconnect: false,
                    ack_stdin: false,
                },
                &mut writer,
                || (None, shutdown),
            ),
        )
        .await
        .expect("stream did not finish");

        assert_eq!(code, ExitCode::SUCCESS);
        let sentinels: Vec<Value> = lines(&writer.buf);
        assert_eq!(sentinels[0], json!({ "sentinel": "reconnecting" }));
        assert_eq!(sentinels[1], json!({ "sentinel": "connected" }));
    }

    #[tokio::test]
    async fn the_first_successful_join_resets_the_backoff() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, Vec::new()));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let request = connection_target(&ctx).unwrap();
        let shutdown = ShutdownToken::new();
        let mut writer = StopOn {
            buf: Vec::new(),
            shutdown: shutdown.clone(),
            needle: "\"connected\"",
            stop_after: 1,
            times: Vec::new(),
        };
        let mut backoff = Backoff::new();
        backoff.next_wait();
        let mut ever_joined = false;
        let intake = std::sync::Mutex::new(super::super::intake::EventIntake::from_ctx(&ctx, None));

        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            run_once(
                &mut writer,
                &request,
                &mut ever_joined,
                &mut backoff,
                false,
                &shutdown,
                None,
                &intake,
            ),
        )
        .await
        .expect("run_once did not finish");

        assert!(matches!(outcome, ConnectOutcome::Shutdown));
        assert!(ever_joined);
        assert_eq!(backoff.next_wait(), Duration::from_secs(1));
    }

    struct UnparseableWriteFails;

    impl Write for UnparseableWriteFails {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if String::from_utf8_lossy(data).contains("unparseable") {
                return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct StopOn {
        buf: Vec<u8>,
        shutdown: ShutdownToken,
        needle: &'static str,
        stop_after: usize,
        times: Vec<(std::time::Instant, String)>,
    }

    impl Write for StopOn {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.extend_from_slice(data);
            let line = String::from_utf8_lossy(data).to_string();
            self.times.push((std::time::Instant::now(), line.clone()));
            if line.contains(self.needle)
                && self
                    .times
                    .iter()
                    .filter(|(_, l)| l.contains(self.needle))
                    .count()
                    >= self.stop_after
            {
                self.shutdown.trigger();
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct EventFlushFails {
        last_was_event: bool,
    }

    impl Write for EventFlushFails {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.last_was_event = String::from_utf8_lossy(data).contains("event_id");
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            if self.last_was_event {
                return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn event_is_never_persisted_when_flush_fails_and_a_fresh_run_emits_it() {
        let cfg = crate::state_store::private_tempdir();
        let seen_path = cfg.path().join("events.seen");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, vec![push(EVENT_A)]));
        let ctx = ctx_for(port, cfg.path());
        let mut failing = EventFlushFails {
            last_was_event: false,
        };
        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, args(true), &mut failing, || {
                (None, ShutdownToken::new())
            }),
        )
        .await
        .expect("stream did not finish");
        assert_eq!(code, ExitCode::from(6));
        assert!(!seen_path.exists());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, vec![push(EVENT_A)]));
        let ctx = ctx_for(port, cfg.path());
        let mut out: Vec<u8> = Vec::new();
        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(&ctx, args(true), &mut out, || (None, ShutdownToken::new())),
        )
        .await
        .expect("stream did not finish");
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(lines(&out)[1]["event_id"], EVENT_A);
        assert!(std::fs::read_to_string(&seen_path)
            .unwrap()
            .contains(EVENT_A));
    }

    #[tokio::test]
    async fn failed_connected_write_stops_the_stream_even_with_reconnect_enabled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_channel(listener, Vec::new()));
        let cfg = crate::state_store::private_tempdir();
        let ctx = ctx_for(port, cfg.path());
        let mut out = ConnectedWriteFails;

        let code = tokio::time::timeout(
            Duration::from_secs(5),
            run_with(
                &ctx,
                StreamArgs {
                    once: false,
                    no_reconnect: false,
                    ack_stdin: false,
                },
                &mut out,
                || (None, ShutdownToken::new()),
            ),
        )
        .await
        .expect("stream kept running after a failed connected write");

        assert_eq!(code, ExitCode::from(6));
    }

    #[tokio::test]
    async fn missing_api_key_envelope_goes_to_injected_writer() {
        let cfg = crate::state_store::private_tempdir();
        let ctx = Ctx {
            api_key: None,
            config_path: cfg.path().join("config.json"),
            ..Default::default()
        };
        let mut out: Vec<u8> = Vec::new();

        let code = run_with(&ctx, args(true), &mut out, || {
            panic!("live I/O must not start before validation")
        })
        .await;

        assert_eq!(code, ExitCode::from(2));
        let raw = String::from_utf8(out.clone()).unwrap();
        assert!(raw.ends_with('\n'));
        let lines = lines(&out);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["ok"], false);
        assert_eq!(lines[0]["error"]["code"], "missing_api_key");
    }

    #[tokio::test]
    async fn error_envelope_carries_security_warnings() {
        let cfg = crate::state_store::private_tempdir();
        let ctx = Ctx {
            api_key: None,
            allow_custom_endpoints: true,
            api_base: Some("https://user:secret@proxy.invalid/v1?token=secret".into()),
            config_path: cfg.path().join("config.json"),
            ..Default::default()
        };
        let mut out: Vec<u8> = Vec::new();

        let code = run_with(&ctx, args(true), &mut out, || {
            panic!("live I/O must not start before validation")
        })
        .await;

        assert_eq!(code, ExitCode::from(2));
        assert!(!String::from_utf8(out.clone()).unwrap().contains("secret"));
        let lines = lines(&out);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0]["security_warnings"][0]["code"],
            "custom_endpoints_allowed"
        );
    }

    #[tokio::test]
    async fn unsupported_scheme_starts_no_live_io() {
        let cfg = crate::state_store::private_tempdir();
        let ctx = Ctx {
            api_key: Some("dummy-key".into()),
            allow_custom_endpoints: true,
            api_base: Some("ftp://proxy.invalid:2121/x".into()),
            config_path: cfg.path().join("config.json"),
            ..Default::default()
        };
        let mut out: Vec<u8> = Vec::new();

        let code = run_with(&ctx, args(true), &mut out, || {
            panic!("live I/O must not start before validation")
        })
        .await;

        assert_eq!(code, ExitCode::from(2));
    }

    #[tokio::test]
    async fn malformed_websocket_authority_is_a_preflight_usage_error() {
        for base in [
            "http://bad host/dummy-route-token",
            "http://localhost:99999/dummy-route-token",
            "http://localhost:0/dummy-route-token",
            "http://localhost:abc/dummy-route-token",
            "http://localhost:/dummy-route-token",
            "ws://[::1]:70000/dummy-route-token",
            "ws://[::1]x/dummy-route-token",
            "ws://[::1]80/dummy-route-token",
            "ws://[::1]:/dummy-route-token",
            "ws://:4000/dummy-route-token",
            "ws://[example.com]:4000/dummy-route-token",
            "ws://node[example.com]:4000/dummy-route-token",
        ] {
            let cfg = crate::state_store::private_tempdir();
            let ctx = Ctx {
                api_key: Some("dummy-key".into()),
                allow_custom_endpoints: true,
                api_base: Some(base.into()),
                config_path: cfg.path().join("config.json"),
                ..Default::default()
            };
            let mut out: Vec<u8> = Vec::new();

            let code = run_with(&ctx, args(false), &mut out, || {
                panic!("live I/O must not start before validation")
            })
            .await;

            assert_eq!(code, ExitCode::from(2), "{base}");
            let raw = String::from_utf8(out).unwrap();
            assert!(!raw.contains("dummy-route-token"), "{raw}");
            assert!(raw.contains("<redacted endpoint>"), "{raw}");
            assert!(raw.contains("custom_endpoints_allowed"), "{raw}");
        }
    }

    #[test]
    fn explicit_ports_are_validated_and_ipv6_hosts_are_kept() {
        assert!(authority_port_is_valid("localhost"));
        assert!(authority_port_is_valid("localhost:4000"));
        assert!(authority_port_is_valid("user@localhost:65535"));
        assert!(authority_port_is_valid("[::1]"));
        assert!(authority_port_is_valid("[::1]:4000"));
        assert!(authority_host_is_valid("localhost:4000"));
        assert!(authority_host_is_valid("user@[::1]:4000"));
        assert!(authority_host_is_valid("[::1%1]:4000"));
        assert!(authority_host_is_valid("[fe80::1%eth0]"));
        assert!(!authority_host_is_valid("[::1%]:4000"));
        assert!(!authority_host_is_valid("[%1]:4000"));
        for bad_host in [
            ":4000",
            "",
            "user@:4000",
            "[example.com]:4000",
            "[]",
            "[1.2.3.4]",
            "node[example.com]:4000",
            "node]:4000",
        ] {
            assert!(!authority_host_is_valid(bad_host), "{bad_host}");
        }
        for bad in [
            "[::1]x",
            "[::1]80",
            "[::1]:",
            "localhost:0",
            "localhost:99999",
            "localhost:abc",
            "localhost:",
            "[::1]:x",
        ] {
            assert!(!authority_port_is_valid(bad), "{bad}");
        }
    }

    #[test]
    fn scoped_ipv6_hosts_reach_the_transport_unchanged() {
        let request = build_request("ws://[::1%1]:4000/socket", "test-key").unwrap();
        assert_eq!(request.uri().host(), Some("[::1%1]"));
        assert!(build_request("ws://[::1%]:4000/socket", "test-key").is_err());
    }

    fn assert_send<T: Send>(_: T) {}

    #[test]
    fn run_future_is_send() {
        let ctx = Ctx::default();
        assert_send(run(&ctx, args(true)));
    }
}
