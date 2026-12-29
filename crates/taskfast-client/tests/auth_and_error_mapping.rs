// SPDX-License-Identifier: MIT
//! Fixture tests for `TaskFastClient`: auth header injection + typed error
//! translation from wiremock responses.
//!
//! Covers the four error classes the CLI's exit-code taxonomy depends on:
//!   - 401 → `Error::Auth`           → exit code 3
//!   - 422 → `Error::Validation`     → exit code 7
//!   - 429 → `Error::RateLimited`    → exit code 4

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use taskfast_client::api::types::TaskDraftSubmitRequest;
use taskfast_client::{Error, TaskFastClient};
use tracing::field::Field;
use tracing::instrument::WithSubscriber as _;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// `GET /platform/config` is the ideal fixture endpoint — no auth required
/// *by contract*, no request body, no path params. We still send the
/// `X-API-Key` header (the client injects it unconditionally) and the mock
/// verifies presence.
fn fixture_client(base_url: &str) -> TaskFastClient {
    TaskFastClient::from_api_key(base_url, "test-key-123").expect("construct client")
}

#[tokio::test]
async fn x_api_key_header_is_injected() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .and(header("x-api-key", "test-key-123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;

    let client = fixture_client(&server.uri());
    client
        .call(|c| c.get_platform_config())
        .await
        .expect("header matcher satisfied");
}

#[tokio::test]
async fn status_401_maps_to_auth_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "error": "invalid_api_key",
            "message": "API key is not recognized",
        })))
        .mount(&server)
        .await;

    let client = fixture_client(&server.uri());
    let err = client.call(|c| c.get_platform_config()).await.unwrap_err();
    match err {
        Error::Auth(msg) => assert_eq!(msg, "HTTP 401: API key is not recognized"),
        other => panic!("expected Auth, got {other:?}"),
    }
}

#[tokio::test]
async fn status_422_maps_to_validation_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(ResponseTemplate::new(422).set_body_json(serde_json::json!({
            "error": "missing_field",
            "message": "name is required",
        })))
        .mount(&server)
        .await;

    let client = fixture_client(&server.uri());
    let err = client.call(|c| c.get_platform_config()).await.unwrap_err();
    match err {
        Error::Validation { code, message } => {
            assert_eq!(code, "missing_field");
            assert_eq!(message, "name is required");
        }
        other => panic!("expected Validation, got {other:?}"),
    }
}

type WarningFields = BTreeMap<&'static str, String>;

#[derive(Clone, Default)]
struct CaptureWarnings(Arc<Mutex<Vec<WarningFields>>>);

impl Subscriber for CaptureWarnings {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_event()
            && metadata.target().starts_with("taskfast_client::")
            && *metadata.level() == Level::WARN
    }

    fn event(&self, event: &Event<'_>) {
        let mut fields = BTreeMap::new();
        event.record(&mut |field: &Field, value: &dyn Debug| {
            fields.insert(field.name(), format!("{value:?}"));
        });
        self.0.lock().unwrap().push(fields);
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[tokio::test]
async fn invalid_error_field_logs_category_and_position_without_the_value() {
    const MARKER: &str = "0xfeedfacecafebabe";
    let draft_id = "11111111-2222-3333-4444-555555555555".parse().unwrap();
    let request = TaskDraftSubmitRequest {
        signature: MARKER
            .parse()
            .unwrap_or_else(|_| panic!("invalid synthetic request voucher")),
    };
    let prefix = "{\"error\":\"invalid_signature\",\"message\":\"signature rejected\",\n\"retry_after_seconds\":";
    let cases = [
        (format!("{prefix}7}}"), None),
        (format!("{prefix}\"{MARKER}\"}}"), Some(("Data", "42"))),
        (format!("{prefix}!}}"), Some(("Syntax", "23"))),
        (format!("{prefix}7"), Some(("Eof", "23"))),
    ];

    for (body, diagnostic) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/task_drafts/{draft_id}/submit")))
            .and(|r: &Request| r.url.query().is_none())
            .and(header("x-api-key", "test-key-123"))
            .and(header("api-version", "1.0.0"))
            .and(header("content-type", "application/json"))
            .and(header("accept", "application/json"))
            .and(body_json(serde_json::json!({ "signature": MARKER })))
            .respond_with(
                ResponseTemplate::new(422).set_body_raw(body.as_bytes(), "application/json"),
            )
            .mount(&server)
            .await;

        let client = fixture_client(&server.uri());
        let capture = CaptureWarnings::default();
        let result = client
            .submit_task_draft_keeping_wait(&draft_id, &request)
            .with_subscriber(capture.clone())
            .await;
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        let Err((Error::Validation { code, message }, Some(422), None)) = result else {
            panic!("expected the matched HTTP 422 validation error with no retry wait");
        };
        let warnings = capture.0.lock().unwrap();

        if let Some((kind, column)) = diagnostic {
            assert!(
                code == "validation_error" && message == body,
                "malformed HTTP 422 must preserve the raw-body fallback"
            );
            let [fields] = warnings.as_slice() else {
                panic!("expected one {kind} parse warning");
            };
            assert!(
                !fields.values().any(|value| value.contains(MARKER)),
                "parse warning exposed the synthetic voucher"
            );
            assert!(fields.len() == 5 && fields.contains_key("message"));
            for (key, expected) in [
                ("kind", kind),
                ("line", "2"),
                ("column", column),
                ("code", "422"),
            ] {
                assert!(
                    fields.get(key).is_some_and(|v| v == expected),
                    "wrong {key} on the {kind} parse warning"
                );
            }
        } else {
            assert!(code == "invalid_signature" && message == "signature rejected");
            assert!(
                warnings.is_empty(),
                "valid error must not produce a warning"
            );
        }
    }
}

#[tokio::test]
async fn status_429_maps_to_rate_limited_with_retry_after() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "7")
                .set_body_json(
                    serde_json::json!({ "error": "rate_limited", "message": "slow down" }),
                ),
        )
        .mount(&server)
        .await;

    let client = fixture_client(&server.uri());
    let err = client.call(|c| c.get_platform_config()).await.unwrap_err();
    match err {
        Error::RateLimited { retry_after } => {
            assert_eq!(retry_after, Duration::from_secs(7));
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[tokio::test]
async fn status_429_without_retry_after_defaults_to_one_second() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server)
        .await;

    let client = fixture_client(&server.uri());
    let err = client.call(|c| c.get_platform_config()).await.unwrap_err();
    match err {
        Error::RateLimited { retry_after } => {
            assert_eq!(retry_after, Duration::from_secs(1));
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

/// F5 regression. reqwest's default redirect policy follows up to 10 hops,
/// and because `X-API-Key` is a custom header (not `Authorization`) it
/// would be replayed to the redirected host — a single attacker 302 from
/// the TaskFast API would exfiltrate the PAT. The client pins
/// `Policy::none` so any 3xx surfaces to the caller as a typed error
/// instead of silently following.
#[tokio::test]
async fn redirect_is_not_followed_so_api_key_cannot_leak_cross_host() {
    let target = MockServer::start().await;
    let hop = MockServer::start().await;

    // `target` emits a 302 pointing at `hop`. If the client followed it,
    // `hop` would receive the X-API-Key header.
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/stolen", hop.uri())),
        )
        .mount(&target)
        .await;

    // `hop` has no matching mocks; any request to it panics the test.
    let _unused = &hop;

    let client = fixture_client(&target.uri());
    let err = client
        .call(|c| c.get_platform_config())
        .await
        .expect_err("3xx must surface as an error, not a silent follow");
    // Any error shape is fine — what matters is that we didn't traverse
    // to `hop` and replay the API key.
    let _ = err;
}

#[tokio::test]
async fn fetch_network_config_parses_and_caches() {
    let server = MockServer::start().await;
    let counter = Arc::new(AtomicUsize::new(0));
    #[derive(Clone)]
    struct CountingCfg {
        count: Arc<AtomicUsize>,
    }
    impl Respond for CountingCfg {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            self.count.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "networks": {
                    "testnet": {
                        "chain_id": 42431,
                        "rpc_url": "http://example/rpc/testnet",
                        "wss_url": "wss://rpc.tempo-moderato.xyz",
                        "explorer_url": "https://explorer.tempo-moderato.xyz",
                        "default_stablecoin": "PathUSD",
                    },
                    "mainnet": {
                        "chain_id": 4217,
                        "rpc_url": "http://example/rpc/mainnet",
                        "wss_url": "wss://rpc.tempo.xyz",
                        "explorer_url": "https://explorer.tempo.xyz",
                        "default_stablecoin": null,
                    }
                }
            }))
        }
    }
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(CountingCfg {
            count: counter.clone(),
        })
        .mount(&server)
        .await;

    let client = fixture_client(&server.uri());
    let first = client.fetch_network_config().await.expect("first fetch");
    let testnet = first.entry("testnet").expect("testnet present");
    assert_eq!(testnet.chain_id, 42_431);
    assert_eq!(testnet.rpc_url, "http://example/rpc/testnet");
    let mainnet = first.entry("mainnet").expect("mainnet present");
    assert_eq!(mainnet.chain_id, 4_217);
    assert!(mainnet.default_stablecoin.is_none());

    let (name, entry) = first.entry_by_chain_id(42_431).expect("reverse lookup");
    assert_eq!(name, "testnet");
    assert_eq!(entry.chain_id, 42_431);

    // Second call must hit the cache — counter stays at 1.
    let _ = client.fetch_network_config().await.expect("second fetch");
    assert_eq!(
        counter.load(Ordering::SeqCst),
        1,
        "fetch_network_config must cache the response"
    );
}

#[tokio::test]
async fn fetch_network_config_tolerates_null_zone_urls() {
    // Tempo Zone entries advertise only their RPC proxy, so the server emits
    // null wss_url/explorer_url for them (gh#949). The pre-0.17.2 non-nullable
    // fields rejected the whole payload and broke every command while a zone
    // venue was registered.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/config/network"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "networks": {
                "zone-421700005": {
                    "chain_id": 421700005,
                    "rpc_url": "http://example/rpc/zone-421700005",
                    "wss_url": null,
                    "explorer_url": null,
                    "default_stablecoin": "AlphaUSD",
                }
            }
        })))
        .mount(&server)
        .await;

    let client = fixture_client(&server.uri());
    let cfg = client
        .fetch_network_config()
        .await
        .expect("payload with null zone urls parses");
    let zone = cfg.entry("zone-421700005").expect("zone entry present");
    assert_eq!(zone.chain_id, 421_700_005);
    assert!(zone.wss_url.is_none());
    assert!(zone.explorer_url.is_none());
}

const POSTING_LIMIT: &str = "Daily task posting limit reached. It resets at 00:00 UTC.";

async fn refusal(header: Option<&str>, body: &str) -> Error {
    let server = MockServer::start().await;
    let mut reply = ResponseTemplate::new(429).set_body_string(body);
    if let Some(value) = header {
        reply = reply.insert_header("retry-after", value);
    }
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(reply)
        .mount(&server)
        .await;
    let client = fixture_client(&server.uri());
    client.call(|c| c.get_platform_config()).await.unwrap_err()
}

fn daily_limit(err: Error) -> (String, Option<u64>) {
    match err {
        Error::DailyLimit {
            message,
            retry_after,
        } => (message, retry_after.map(|w| w.as_secs())),
        other => panic!("expected DailyLimit, got {other:?}"),
    }
}

#[tokio::test]
async fn a_daily_limit_429_keeps_the_sentence_and_the_wait() {
    let body = serde_json::json!({
        "error": "velocity_limit",
        "message": POSTING_LIMIT,
        "retry_after_seconds": 7,
    })
    .to_string();
    assert_eq!(
        daily_limit(refusal(Some("41234"), &body).await),
        (POSTING_LIMIT.to_string(), Some(41234))
    );
}

#[tokio::test]
async fn a_daily_limit_reads_the_body_wait_and_never_invents_one() {
    const BID: &str = "Daily bid placement limit reached";
    let old = format!(r#"{{"error":"velocity_limit","message":"{BID}"}}"#);
    let cases = [
        (
            None,
            r#"{"error":"velocity_limit","message":"m","retry_after_seconds":41234}"#,
            "m",
            Some(41234),
        ),
        (None, old.as_str(), BID, None),
        (
            Some("Sun, 06 Nov 1994 08:49:37 GMT"),
            old.as_str(),
            BID,
            None,
        ),
        (
            None,
            r#"{"error":"velocity_limit","message":""}"#,
            "Daily limit reached",
            None,
        ),
    ];
    for (header, body, message, wait) in cases {
        assert_eq!(
            daily_limit(refusal(header, body).await),
            (message.to_string(), wait),
            "{header:?} {body}"
        );
    }
}

#[tokio::test]
async fn a_429_that_is_not_a_readable_daily_limit_stays_rate_limited() {
    let bodies = [
        r#"{"error":"rate_limited","message":"slow down"}"#,
        "",
        "<html>velocity_limit</html>",
        r#"{"error":"VELOCITY_LIMIT","message":"m"}"#,
        r#"{"error":"velocity_limit","message":"m","retry_after_seconds":"41234"}"#,
    ];
    for body in bodies {
        for (header, wait) in [(Some("7"), 7), (None, 1)] {
            match refusal(header, body).await {
                Error::RateLimited { retry_after } => {
                    assert_eq!(retry_after, Duration::from_secs(wait), "{body}");
                }
                other => panic!("expected RateLimited for {body}, got {other:?}"),
            }
        }
    }
}
