// SPDX-License-Identifier: MIT
//! `taskfast events schema` fetches the public spec without credentials and
//! never follows a redirect.

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::events::{run, Command, SchemaArgs};
use taskfast_cli::cmd::Ctx;
use taskfast_cli::Environment;

fn ctx_for(server: &MockServer, key: Option<&str>) -> Ctx {
    Ctx {
        api_key: key.map(String::from),
        environment: Environment::Local,
        api_base: Some(server.uri()),
        config_path: std::path::PathBuf::from("/dev/null"),
        dry_run: false,
        quiet: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn schema_does_not_follow_a_redirect() {
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"asyncapi": "2.6.0"})))
        .mount(&target)
        .await;
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/asyncapi.json"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/spec", target.uri())),
        )
        .mount(&origin)
        .await;

    let err = run(
        &ctx_for(&origin, None),
        Command::Schema(SchemaArgs { event: None }),
    )
    .await
    .expect_err("a redirect is an error");

    assert!(err.to_string().contains("302"), "{err}");
    assert!(target.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn schema_body_over_the_cap_is_refused() {
    let server = MockServer::start().await;
    let body = format!("{{\"x\":\"{}\"}}", "a".repeat(16 * 1024 * 1024));
    Mock::given(method("GET"))
        .and(path("/asyncapi.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let err = run(
        &ctx_for(&server, None),
        Command::Schema(SchemaArgs { event: None }),
    )
    .await
    .expect_err("an oversized body is an error");

    assert!(err.to_string().contains("safety cap"), "{err}");
}
