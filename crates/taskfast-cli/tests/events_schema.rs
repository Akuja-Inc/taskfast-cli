// SPDX-License-Identifier: MIT
//! `taskfast events schema` fetches the public spec without credentials and
//! never follows a redirect.

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use taskfast_cli::cmd::events::{run, Command, SchemaArgs};
use taskfast_cli::cmd::{CmdError, Ctx};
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
        &ctx_for(&origin, Some("secret-key")),
        Command::Schema(SchemaArgs { event: None }),
    )
    .await
    .expect_err("a redirect is an error");

    assert!(!matches!(err, CmdError::Validation { .. }), "{err:?}");
    assert!(target.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn schema_sends_no_api_key_and_prints_the_spec() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/asyncapi.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"asyncapi": "2.6.0"})))
        .mount(&server)
        .await;

    let envelope = run(
        &ctx_for(&server, Some("secret-key")),
        Command::Schema(SchemaArgs { event: None }),
    )
    .await
    .unwrap();

    let v = serde_json::to_value(&envelope).unwrap();
    assert_eq!(v["data"]["asyncapi"], "2.6.0");
    let sent = &server.received_requests().await.unwrap()[0];
    assert!(sent.headers.get("x-api-key").is_none());
}
