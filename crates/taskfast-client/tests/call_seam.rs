// SPDX-License-Identifier: MIT
//! `TaskFastClient::call` unwraps a generated call and maps its error to the
//! typed `Error`; `call_ok` and `probe_profile` return on headers.

use std::time::Duration;

use taskfast_client::{Error, TaskFastClient};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn serve(response: ResponseTemplate) -> (MockServer, TaskFastClient) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(response)
        .mount(&server)
        .await;
    let client = TaskFastClient::from_api_key(&server.uri(), "k").unwrap();
    (server, client)
}

fn envelope(status: u16, code: &str, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(status)
        .set_body_json(serde_json::json!({ "error": code, "message": message }))
}

#[tokio::test]
async fn call_returns_the_unwrapped_body_on_200() {
    let (_server, client) =
        serve(ResponseTemplate::new(200).set_body_json(serde_json::json!({}))).await;
    let body = client.call(|c| c.get_platform_config()).await.unwrap();
    assert!(serde_json::to_value(&body).unwrap().is_object());
}

#[tokio::test]
async fn call_maps_every_error_class() {
    for (status, template) in [
        (401, envelope(401, "invalid_api_key", "nope")),
        (409, envelope(409, "conflict_code", "state clash")),
        (422, envelope(422, "missing_field", "name is required")),
    ] {
        let (_server, client) = serve(template).await;
        let new = client.call(|c| c.get_platform_config()).await.unwrap_err();
        match (status, &new) {
            (401, Error::Auth(_)) => {}
            (409 | 422, Error::Validation { code, .. }) => assert_ne!(code, ""),
            other => panic!("unexpected mapping {other:?}"),
        }
    }
}

#[tokio::test]
async fn call_sends_one_request_and_does_not_retry_a_503() {
    let (server, client) = serve(ResponseTemplate::new(503)).await;
    let err = client.call(|c| c.get_platform_config()).await.unwrap_err();
    assert!(matches!(err, Error::Server(_)), "got {err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn call_sends_one_request_and_returns_the_429_retry_after() {
    let (server, client) = serve(
        ResponseTemplate::new(429)
            .insert_header("retry-after", "7")
            .set_body_json(serde_json::json!({ "error": "rate_limited", "message": "slow" })),
    )
    .await;
    let err = client.call(|c| c.get_platform_config()).await.unwrap_err();
    match err {
        Error::RateLimited { retry_after } => {
            assert_eq!(retry_after, std::time::Duration::from_secs(7));
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

async fn stalled(status: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let head = format!("HTTP/1.1 {status}\r\nContent-Length: 100\r\n\r\npartial");
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 8192];
        let _ = tcp.read(&mut buf).await;
        tcp.write_all(head.as_bytes()).await.unwrap();
        while matches!(tcp.read(&mut buf).await, Ok(n) if n > 0) {}
    });
    format!("http://127.0.0.1:{port}")
}

#[tokio::test]
async fn call_ok_returns_none_without_waiting_for_the_error_body() {
    let client = TaskFastClient::from_api_key(&stalled("502 Bad Gateway").await, "k").unwrap();
    let got = tokio::time::timeout(
        Duration::from_secs(3),
        client.call_ok(|c| c.get_platform_config()),
    )
    .await
    .expect("call_ok waited for the error body");
    assert!(got.is_none());
}

#[tokio::test]
async fn call_ok_sends_one_request_and_returns_none_on_503() {
    let (server, client) = serve(ResponseTemplate::new(503)).await;
    assert!(client.call_ok(|c| c.get_platform_config()).await.is_none());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn call_ok_returns_the_body_on_200() {
    let (_server, client) =
        serve(ResponseTemplate::new(200).set_body_json(serde_json::json!({}))).await;
    let body = client.call_ok(|c| c.get_platform_config()).await.unwrap();
    assert!(serde_json::to_value(&body).unwrap().is_object());
}

async fn serve_profile(response: ResponseTemplate) -> (MockServer, TaskFastClient) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/agents/me"))
        .respond_with(response)
        .mount(&server)
        .await;
    let client = TaskFastClient::from_api_key(&server.uri(), "k").unwrap();
    (server, client)
}

#[tokio::test]
async fn probe_profile_returns_none_on_404_without_waiting_for_the_body() {
    let client = TaskFastClient::from_api_key(&stalled("404 Not Found").await, "k").unwrap();
    let got = tokio::time::timeout(Duration::from_secs(3), client.probe_profile())
        .await
        .expect("probe_profile waited for the error body")
        .unwrap();
    assert!(got.is_none());
}

#[tokio::test]
async fn probe_profile_sends_one_request_on_404() {
    let (server, client) = serve_profile(ResponseTemplate::new(404)).await;
    assert!(client.probe_profile().await.unwrap().is_none());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn probe_profile_maps_401_to_auth_and_does_not_retry_a_503() {
    let (_server, client) = serve_profile(envelope(401, "invalid_api_key", "nope")).await;
    let err = client.probe_profile().await.unwrap_err();
    assert!(matches!(err, Error::Auth(_)), "got {err:?}");

    let (server, client) = serve_profile(ResponseTemplate::new(503)).await;
    let err = client.probe_profile().await.unwrap_err();
    assert!(matches!(err, Error::Server(_)), "got {err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
