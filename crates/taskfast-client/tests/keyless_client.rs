// SPDX-License-Identifier: MIT
//! The keyless client refuses redirects and sends no API key.
use taskfast_client::keyless_http_client;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn keyless_client_does_not_follow_redirects() {
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/landed"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&target)
        .await;
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/start"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/landed", target.uri())),
        )
        .mount(&origin)
        .await;

    let resp = keyless_http_client()
        .unwrap()
        .get(format!("{}/start", origin.uri()))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status().as_u16(), 302);
    assert!(target.received_requests().await.unwrap().is_empty());
    let sent = &origin.received_requests().await.unwrap()[0];
    assert!(sent.headers.get("x-api-key").is_none());
}
