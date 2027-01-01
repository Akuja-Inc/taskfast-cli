// SPDX-License-Identifier: MIT
#![doc = "Correlation-id capture and clearing for generated calls and the storage PUT; `request_path.rs` holds the hand-written routes."]
use std::collections::HashMap;

use taskfast_client::{put_presigned_upload, take_last_corr, TaskFastClient};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn with_id(status: u16, id: &str) -> ResponseTemplate {
    ResponseTemplate::new(status)
        .insert_header("x-request-id", id)
        .set_body_json(serde_json::json!({}))
}

fn unreachable_port() -> (String, tokio::net::TcpSocket) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let uri = format!("http://{}", socket.local_addr().unwrap());
    (uri, socket)
}

#[tokio::test]
async fn correlation_is_captured_cleared_and_never_fed_by_third_parties() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(with_id(200, "gen-ok"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/agents/me/readiness"))
        .respond_with(with_id(401, "gen-401"))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/stored"))
        .respond_with(with_id(403, "r2-must-not-win"))
        .mount(&server)
        .await;

    let client = TaskFastClient::from_api_key(&server.uri(), "k").unwrap();
    let _ = take_last_corr();

    let _ = client.call(|c| c.get_platform_config()).await;
    assert_eq!(take_last_corr().as_deref(), Some("gen-ok"), "generated 2xx");

    assert!(client.call(|c| c.get_agent_readiness()).await.is_err());
    assert_eq!(
        take_last_corr().as_deref(),
        Some("gen-401"),
        "generated non-2xx"
    );

    let _ = client.call(|c| c.get_platform_config()).await;
    let file = tempfile_with(b"x");
    let put = put_presigned_upload(
        &format!("{}/stored", server.uri()),
        &HashMap::new(),
        file,
        1,
    )
    .await;
    assert!(put.is_err());
    assert_eq!(
        take_last_corr().as_deref(),
        Some("gen-ok"),
        "third-party PUT must not touch correlation"
    );

    let _ = client.call(|c| c.get_platform_config()).await;
    let (dead_uri, _reserved) = unreachable_port();
    let dead = TaskFastClient::from_api_key(&dead_uri, "k").unwrap();
    assert!(dead.call(|c| c.get_platform_config()).await.is_err());
    assert_eq!(take_last_corr(), None, "generated transport error clears");
}

fn tempfile_with(bytes: &[u8]) -> std::fs::File {
    let path = std::env::temp_dir().join(format!("tf-corr-{}", uuid::Uuid::new_v4()));
    std::fs::write(&path, bytes).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    file
}
