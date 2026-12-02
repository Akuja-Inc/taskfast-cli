// SPDX-License-Identifier: MIT
//! `eth_call_checked` and node revert data.

use alloy_primitives::Bytes;
use serde_json::{json, Value};
use taskfast_agent::tempo_rpc::{CallOutcome, RpcError, TempoRpcClient};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn node(body: Value) -> (MockServer, TempoRpcClient) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    let rpc = TempoRpcClient::with_default_client(server.uri());
    (server, rpc)
}

async fn outcome(body: Value) -> Result<CallOutcome, RpcError> {
    let (_server, rpc) = node(body).await;
    rpc.eth_call_checked(
        alloy_primitives::Address::with_last_byte(1),
        &Bytes::from(vec![1, 2, 3, 4]),
    )
    .await
}

#[tokio::test]
async fn a_result_is_returned_bytes() {
    let got = outcome(json!({"jsonrpc": "2.0", "id": 1, "result": "0x0102"})).await;

    assert_eq!(got.unwrap(), CallOutcome::Returned(vec![1, 2]));
}

#[tokio::test]
async fn hex_error_data_is_the_exact_revert_bytes() {
    let got = outcome(json!({
        "jsonrpc": "2.0", "id": 1,
        "error": {"code": 3, "message": "execution reverted", "data": "0xdeadbeef"},
    }))
    .await;

    assert_eq!(
        got.unwrap(),
        CallOutcome::Reverted(vec![0xde, 0xad, 0xbe, 0xef])
    );
}

#[tokio::test]
async fn nested_error_data_is_the_exact_revert_bytes() {
    let got = outcome(json!({
        "jsonrpc": "2.0", "id": 1,
        "error": {"code": 3, "message": "execution reverted", "data": {"data": "0xdeadbeef"}},
    }))
    .await;

    assert_eq!(
        got.unwrap(),
        CallOutcome::Reverted(vec![0xde, 0xad, 0xbe, 0xef])
    );
}

#[tokio::test]
async fn an_error_without_usable_data_stays_an_error() {
    let bodies = [
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": 3, "message": "execution reverted"}}),
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32000, "message": "boom", "data": "not hex"}}),
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32000, "message": "boom", "data": {"a": 1}}}),
    ];
    for body in bodies {
        let got = outcome(body.clone()).await;

        assert!(matches!(got, Err(RpcError::Rpc { .. })), "{body}: {got:?}");
    }
}

#[tokio::test]
async fn revert_bytes_outside_an_execution_revert_stay_an_error() {
    let got = outcome(json!({
        "jsonrpc": "2.0", "id": 1,
        "error": {"code": -32602, "message": "invalid params", "data": "0xdeadbeef"},
    }))
    .await;

    assert!(
        matches!(got, Err(RpcError::Rpc { code: -32602, .. })),
        "{got:?}"
    );
}

#[tokio::test]
async fn a_reply_with_both_result_and_error_is_refused() {
    let got = outcome(json!({
        "jsonrpc": "2.0", "id": 1, "result": "0x0102",
        "error": {"code": 3, "message": "execution reverted", "data": "0xdeadbeef"},
    }))
    .await;

    assert!(matches!(got, Err(RpcError::Decode(_))), "{got:?}");
}
