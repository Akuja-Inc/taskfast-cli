// SPDX-License-Identifier: MIT
#![doc = "One failure table for every hand-written route: what it sends and what each reply becomes."]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use taskfast_client::{take_last_corr, Error, Result, TaskFastClient, UploadTarget};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::instrument::WithSubscriber as _;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ID: &str = "11111111-1111-1111-1111-111111111111";
const CAP: usize = 16 * 1024 * 1024;
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const ROUTES: [&str; 15] = [
    "profile",
    "multipart",
    "initiate artifact",
    "initiate input",
    "initiate sample",
    "complete",
    "complete sample",
    "download input",
    "download sample",
    "download artifact",
    "network",
    "bids",
    "agent",
    "quote",
    "events",
];

async fn run(route: &str, base: &str, expired: bool) -> Result<String> {
    let c = TaskFastClient::from_api_key(base, "test-key").unwrap();
    let id: uuid::Uuid = ID.parse().unwrap();
    let now = jiff::Timestamp::now();
    let mins = jiff::SignedDuration::from_mins;
    let ticket = if expired {
        now - mins(60)
    } else {
        now + mins(15)
    };
    let initiate = |target| c.initiate_upload(target, &id, "a.txt", "text/plain", 5);
    let shown = |v: Option<_>| v.map_or("none".to_string(), |v| format!("{v:?}"));
    let stream = |r: reqwest::Response| async { r.bytes().await.unwrap().len().to_string() };
    Ok(match route {
        "profile" => c
            .get_user_profile()
            .await?
            .map_or("none".into(), |p| p.email),
        "multipart" => c
            .upload_multipart::<Value>(
                UploadTarget::InputFile,
                &id,
                "a.txt".into(),
                "text/plain".into(),
                b"hello".to_vec(),
            )
            .await?
            .to_string(),
        "initiate artifact" => shown(initiate(UploadTarget::Artifact).await?),
        "initiate input" => shown(initiate(UploadTarget::InputFile).await?),
        "initiate sample" => shown(initiate(UploadTarget::BidSample).await?),
        "complete" => c
            .complete_upload::<Value>(UploadTarget::Artifact, &id, &id, ticket)
            .await?
            .to_string(),
        "complete sample" => c
            .complete_upload::<Value>(UploadTarget::BidSample, &id, &id, ticket)
            .await?
            .to_string(),
        "download input" => stream(c.download_task_input_file(&id, &id).await?).await,
        "download sample" => stream(c.download_bid_sample(&id).await?).await,
        "download artifact" => stream(c.download_artifact(&id, &id).await?).await,
        "network" => c.fetch_network_config().await?.networks.len().to_string(),
        "bids" => {
            let query = [("max_price", "1.10".to_string())];
            let page = c.list_task_bids_exact(&id, &query).await?;
            page.data[0].price.clone().unwrap()
        }
        "agent" => c.get_agent_profile_raw().await?.to_string(),
        "quote" => c.escrow_quote(&id).await?.deposit_base,
        "events" => c
            .list_agent_events_raw(Some("c/1"), Some(5))
            .await?
            .to_string(),
        "asyncapi" => TaskFastClient::get_asyncapi_raw(base).await?.to_string(),
        other => panic!("no route {other}"),
    })
}

fn request_of(route: &str) -> (String, &'static str) {
    const GET: &str = "x-api-key";
    const POST: &str = "content-length content-type x-api-key";
    let uploads = |seg: &str| format!("POST /api/tasks/{ID}/{seg}/uploads");
    match route {
        "profile" => ("GET /api/users/me".into(), GET),
        "multipart" => (format!("POST /api/tasks/{ID}/input_files"), POST),
        "initiate artifact" => (uploads("artifacts"), POST),
        "initiate input" => (uploads("input_files"), POST),
        "initiate sample" => (uploads("bid_samples"), POST),
        "complete" => (format!("{}/{ID}/complete", uploads("artifacts")), GET),
        "complete sample" => (format!("{}/{ID}/complete", uploads("bid_samples")), GET),
        "download input" => (
            format!("GET /api/tasks/{ID}/input_files/{ID}/download"),
            GET,
        ),
        "download sample" => (format!("GET /api/bid_samples/{ID}/download"), GET),
        "download artifact" => (format!("GET /api/tasks/{ID}/artifacts/{ID}/download"), GET),
        "network" => ("GET /api/config/network".into(), GET),
        "bids" => (
            format!("GET /api/tasks/{ID}/bids?max_price=1.10"),
            "api-version x-api-key",
        ),
        "agent" => ("GET /api/agents/me".into(), GET),
        "quote" => (format!("GET /api/bids/{ID}/escrow/quote"), GET),
        "events" => ("GET /api/agents/me/events?cursor=c%2F1&limit=5".into(), GET),
        _ => ("GET /api/asyncapi.json".into(), ""),
    }
}

fn success_of(route: &str) -> (String, String) {
    let address = format!("0x{}", "a".repeat(40));
    let (body, shown) = match route {
        "profile" => (
            json!({"name": "A", "email": "a@example.test"}),
            "a@example.test",
        ),
        r if r.starts_with("initiate") => (json!({"method": "multipart"}), "Multipart"),
        "network" => (json!({"networks": {}}), "0"),
        "bids" => (
            json!({
                "data": [{
                    "task_id": ID, "id": ID, "agent_id": ID, "price": "1.000001",
                    "pitch": null, "pitch_truncated": false, "portfolio_url": null,
                    "samples": [], "status": "pending", "created_at": "2026-12-27T00:00:00Z",
                    "trust_score": null, "rating": null, "review_count": 0,
                    "finished_tasks": 0, "delivered_share": null, "disputes_lost": null,
                }],
                "meta": {"has_more": false, "next_cursor": null, "total_count": 1,
                    "open_count": 1, "arrived_since_first_page": 0},
            }),
            "1.000001",
        ),
        "quote" => (
            json!({"task_id": ID, "bid_id": ID, "poster_address": address,
                "token_address": address, "chain_id": 1, "decimals": 6,
                "deposit_base": "100", "total_debit_base": "101"}),
            "100",
        ),
        r if r.starts_with("download") => (json!({"a": 1}), "7"),
        _ => (json!({"a": 1}), r#"{"a":1}"#),
    };
    (body.to_string(), shown.to_string())
}

fn replies() -> Vec<(&'static str, u16, String, &'static str, &'static str)> {
    const UNREAD: &str = "classify_response: failed to read body";
    const NOT_ENVELOPE: &str = "classify_response: invalid error envelope";
    const EOF: &str = "decode: EOF while parsing a value at line 1 column 0";
    let e = |code: &str| json!({"error": code, "message": "why"}).to_string();
    let html = || "<html>".to_string();
    let too_large = json!({"error": "file_too_large", "message": "why", "max_bytes": 9});
    vec![
        ("302", 302, String::new(), "server: HTTP 302: 302", ""),
        ("401", 401, e("bad_key"), "auth: HTTP 401: why", ""),
        ("403", 403, e("no"), "auth: HTTP 403: why", ""),
        ("404", 404, e("gone"), "validation (gone): why", ""),
        ("409", 409, e("clash"), "validation (clash): why", ""),
        (
            "413",
            413,
            too_large.to_string(),
            "validation (file_too_large): why (max_bytes: 9)",
            "",
        ),
        ("422", 422, e("bad"), "validation (bad): why", ""),
        (
            "429",
            429,
            e("rate_limited"),
            "rate limited (retry in 7s)",
            "",
        ),
        ("500", 500, e("boom"), "server: HTTP 500: why", ""),
        ("503", 503, e("later"), "server: HTTP 503: why", ""),
        ("500 empty", 500, String::new(), "server: HTTP 500: 500", ""),
        (
            "500 not json",
            500,
            html(),
            "server: HTTP 500: <html>",
            NOT_ENVELOPE,
        ),
        (
            "500 oversized",
            500,
            "x".repeat(64 * 1024 + 1),
            "server: HTTP 500: 500",
            UNREAD,
        ),
        ("200 empty", 200, String::new(), EOF, ""),
        (
            "200 not json",
            200,
            html(),
            "decode: expected value at line 1 column 1",
            "",
        ),
        (
            "200 oversized",
            200,
            " ".repeat(CAP + 1),
            "server: response body exceeds 16777216-byte safety cap",
            "",
        ),
    ]
}

fn expected(route: &str, reply: &str, status: u16, body: &str, shared: &str) -> String {
    let ok = (200..300).contains(&status);
    match route {
        "asyncapi" if !ok => format!("server: GET /asyncapi.json → HTTP {status}"),
        "profile" | "initiate artifact" | "initiate input" if status == 404 => "none".into(),
        "bids" if status == 201 => "server: HTTP 201: 201".into(),
        r if r.starts_with("download") && ok => body.len().to_string(),
        "quote" if matches!(reply, "200 empty" | "200 not json") => {
            "decode: escrow quote is not a JSON object".into()
        }
        _ => shared.into(),
    }
}

#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
        m.is_event() && m.target().starts_with("taskfast_client::")
    }
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut |f: &tracing::field::Field, v: &dyn std::fmt::Debug| {
            if f.name() == "message" {
                self.0.lock().unwrap().push(format!("{v:?}"));
            }
        });
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn all_routes() -> impl Iterator<Item = &'static str> {
    ROUTES.into_iter().chain(["asyncapi"])
}

#[tokio::test]
async fn every_route_sends_one_request_and_maps_every_reply() {
    let _turn = TURN.lock().await;
    let server = MockServer::start().await;
    let base = format!("{}/api", server.uri());
    for route in all_routes() {
        let (success, shown) = success_of(route);
        let mut cases = replies();
        cases.push(("200", 200, success.clone(), &shown, ""));
        cases.push(("201", 201, success, &shown, ""));
        for (reply, status, body, shared, warning) in cases {
            let at = format!("{route} / {reply}");
            let want = expected(route, reply, status, &body, shared);
            server.reset().await;
            let (line, _) = request_of(route);
            let (verb, target) = line.split_once(' ').unwrap();
            Mock::given(method(verb))
                .and(path(target.split('?').next().unwrap()))
                .and(move |sent: &wiremock::Request| {
                    std::panic::catch_unwind(|| check_request(route, sent)).is_ok()
                })
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("x-request-id", at.as_str())
                        .insert_header("retry-after", "7")
                        .insert_header("location", "/api/elsewhere")
                        .set_body_string(body),
                )
                .mount(&server)
                .await;
            let _ = take_last_corr();
            let warnings = Warnings::default();
            let call = run(route, &base, status == 503).with_subscriber(warnings.clone());
            let got = tokio::time::timeout(Duration::from_secs(20), call)
                .await
                .unwrap_or_else(|_| panic!("{at}: did not return"))
                .unwrap_or_else(|e| e.to_string());
            assert_eq!(got, want, "{at}");
            assert_eq!(take_last_corr().as_deref(), Some(at.as_str()), "{at}");
            let quiet = route == "asyncapi" || warning.is_empty();
            let logged = if quiet {
                vec![]
            } else {
                vec![warning.to_string()]
            };
            assert_eq!(*warnings.0.lock().unwrap(), logged, "{at}");

            let sent = server.received_requests().await.unwrap();
            assert_eq!(sent.len(), 1, "{at}: {sent:?}");
            check_request(route, &sent[0]);
        }
    }
}

fn check_request(route: &str, sent: &wiremock::Request) {
    let (line, names) = request_of(route);
    let query = sent.url.query().map_or(String::new(), |q| format!("?{q}"));
    assert_eq!(format!("{} {}{query}", sent.method, sent.url.path()), line);
    let mut have: Vec<_> = sent.headers.keys().map(|k| k.as_str()).collect();
    have.sort_unstable();
    let mut want: Vec<_> = names.split_whitespace().chain(["accept", "host"]).collect();
    want.sort_unstable();
    assert_eq!(have, want, "{route}");
    let header = |name: &str| sent.headers.get(name).map(|v| v.to_str().unwrap());
    let bids = route == "bids";
    assert_eq!(
        header("accept"),
        Some(if bids { "application/json" } else { "*/*" })
    );
    assert_eq!(header("api-version"), bids.then_some("1.0.0"));
    assert_eq!(
        header("x-api-key"),
        (route != "asyncapi").then_some("test-key")
    );
    let body = String::from_utf8(sent.body.clone()).unwrap();
    if route.starts_with("initiate") {
        assert_eq!(header("content-type"), Some("application/json"));
        let ticket = json!({"filename": "a.txt", "content_type": "text/plain", "size_bytes": 5});
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), ticket);
    } else if route == "multipart" {
        let boundary = header("content-type")
            .and_then(|v| v.strip_prefix("multipart/form-data; boundary="))
            .unwrap();
        let part = "Content-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n\
                    Content-Type: text/plain\r\n\r\nhello";
        assert_eq!(
            body,
            format!("--{boundary}\r\n{part}\r\n--{boundary}--\r\n")
        );
    } else {
        assert_eq!(body, "", "{route}");
    }
}

#[tokio::test]
async fn every_route_reports_a_refused_connection_and_clears_the_correlation_id() {
    let _turn = TURN.lock().await;
    let server = MockServer::start().await;
    let ok = ResponseTemplate::new(200).insert_header("x-request-id", "earlier");
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(ok)
        .mount(&server)
        .await;
    let reserved = tokio::net::TcpSocket::new_v4().unwrap();
    reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let dead = format!("http://{}", reserved.local_addr().unwrap());
    for route in all_routes() {
        let _ = run("agent", &server.uri(), true).await;
        let err = run(route, &dead, true).await.expect_err(route);
        assert!(matches!(err, Error::Network(_)), "{route}: {err:?}");
        assert_eq!(take_last_corr(), None, "{route}");
    }
}

async fn stall(listener: &TcpListener, status: u16) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    read_head(&mut stream).await;
    let head = format!("HTTP/1.1 {status} X\r\ncontent-length: 1000\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream
}

async fn read_head(stream: &mut TcpStream) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
}

#[tokio::test]
async fn replies_that_need_no_body_return_before_it_arrives() {
    let _turn = TURN.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let promptly = Duration::from_secs(5);
    for (route, status) in [
        ("profile", 404),
        ("initiate artifact", 404),
        ("initiate input", 404),
        ("asyncapi", 500),
    ] {
        let call = tokio::time::timeout(promptly, run(route, &base, false));
        let (got, _open) = tokio::join!(call, stall(&listener, status));
        let got = got.unwrap_or_else(|_| panic!("{route}: waited for the body"));
        let got = got.unwrap_or_else(|e| e.to_string());
        assert_eq!(got, expected(route, "", status, "", ""), "{route}");
    }
    let client = TaskFastClient::from_api_key(&base, "test-key").unwrap();
    let id = ID.parse().unwrap();
    let call = tokio::time::timeout(promptly, client.download_artifact(&id, &id));
    let (got, _open) = tokio::join!(call, stall(&listener, 200));
    assert_eq!(got.expect("waited for the file").unwrap().status(), 200);
}

fn hold_clock() -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let task = tokio::task::spawn_blocking(move || {
        let _ = held.recv();
    });
    (release, task)
}

#[tokio::test(start_paused = true)]
async fn every_route_keeps_its_own_timeout() {
    let _turn = TURN.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    for route in all_routes() {
        let (release, clock) = hold_clock();
        let peer = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_head(&mut stream).await;
            drop(release);
            let _ = clock.await;
            stream
        };
        let started = tokio::time::Instant::now();
        let (got, _open) = tokio::join!(run(route, &base, true), peer);
        let spent = started.elapsed().as_secs();
        let err = got.expect_err(route);
        assert!(
            matches!(&err, Error::Network(e) if e.is_timeout()),
            "{route}: {err:?}"
        );
        let want = match route {
            r if r.starts_with("complete") => 240,
            r if r.starts_with("download") => 600,
            _ => 30,
        };
        assert_eq!(spent, want, "{route}");
    }
}
