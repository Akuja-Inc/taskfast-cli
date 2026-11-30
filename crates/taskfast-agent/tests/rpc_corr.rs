// SPDX-License-Identifier: MIT
//! JSON-RPC calls clear the trace request id and never record one.

use taskfast_agent::tempo_rpc::{RpcError, TempoRpcClient};
use taskfast_client::{take_last_corr, TaskFastClient};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn rpc_calls_leave_no_stale_id_and_record_none() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-request-id", "api-1")
                .set_body_json(serde_json::json!({})),
        )
        .mount(&api)
        .await;
    let rpc_node = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-request-id", "rpc-9")
                .set_body_json(serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"})),
        )
        .mount(&rpc_node)
        .await;

    let client = TaskFastClient::from_api_key(&api.uri(), "k").unwrap();
    let rpc = TempoRpcClient::with_default_client(rpc_node.uri());
    let _ = take_last_corr();

    let _ = client.call(|c| c.get_platform_config()).await;
    assert_eq!(rpc.chain_id().await.unwrap(), 1);
    assert_eq!(
        take_last_corr(),
        None,
        "stale API id must be cleared by an RPC call"
    );

    assert_eq!(rpc.chain_id().await.unwrap(), 1);
    assert_eq!(
        take_last_corr(),
        None,
        "an RPC response header must not be recorded"
    );

    let _ = client.call(|c| c.get_platform_config()).await;
    assert_eq!(
        take_last_corr().as_deref(),
        Some("api-1"),
        "non-RPC API calls keep recording"
    );

    let bad_gateway = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502).insert_header("x-request-id", "rpc-502"))
        .mount(&bad_gateway)
        .await;
    let failing = TempoRpcClient::with_default_client(bad_gateway.uri());
    let _ = client.call(|c| c.get_platform_config()).await;
    let err = failing.chain_id().await.unwrap_err();
    assert!(matches!(err, RpcError::Http { status: 502, .. }), "{err:?}");
    assert_eq!(
        take_last_corr(),
        None,
        "a 502 from the RPC node clears the id and records none"
    );
}
