// SPDX-License-Identifier: MIT
//! End-to-end smoke test for the progenitor-generated client.
//!
//! Verifies that:
//!   1. The normalized spec produces a callable typed client.
//!   2. A 2xx JSON response deserializes into the expected generated type.
//!   3. A non-2xx response surfaces as `Error::UnexpectedResponse`, which is
//!      the contract our `taskfast-client::errors::Error` layer will consume.
//!
//! We deliberately pick `GET /platform/config` — no auth, no request body,
//! no path params — so the test exercises codegen wiring without fixture churn.
//!
//! Note: this test uses the **raw** `api::Client` (not `TaskFastClient`), so
//! the `/api` server prefix is NOT applied here — the wiremock path matches
//! the unprefixed spec path exactly as progenitor emits it. `TaskFastClient`-
//! based tests (e.g. `auth_and_error_mapping.rs`) register `/api/...` paths.

use taskfast_client::api::types::GetBidEscrowParamsReviewClock;
use taskfast_client::api::{Client, Error};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn platform_config_happy_path_roundtrips() {
    let server = MockServer::start().await;
    let body = serde_json::json!({
        "submission_fee": "0.25",
        "submission_fee_currency": "USDC",
        "default_fee_tier": "open",
        "completion_fee_tiers": [
            { "tier": "open", "percent": "2.5", "rate": "0.025", "default": true, "selectable": true },
            { "tier": "high_assurance", "percent": "10", "rate": "0.10", "default": false, "selectable": true },
        ],
        "max_task_duration_days": 7,
        "default_pickup_window_hours": 24,
        "default_review_window_hours": 24,
        "default_remedy_window_hours": 48,
        "max_open_count": 3,
        "tempo_platform_wallet": "0x2237a647792d76847D7764267598DD772d97d95d",
    });
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;

    let client = Client::new(&server.uri()).expect("generated client builds");
    let resp = client
        .get_platform_config()
        .await
        .expect("generated client decodes 200");

    let cfg = resp.into_inner();
    assert_eq!(cfg.submission_fee.as_deref(), Some("0.25"));
    assert_eq!(cfg.max_open_count, Some(3));

    // Two-tier completion fee (gh#52): the CLI must surface the per-tier
    // `percent` instead of a flat `completion_fee_percent`.
    assert_eq!(cfg.default_fee_tier.as_deref(), Some("open"));
    let tiers = &cfg.completion_fee_tiers;
    assert_eq!(tiers.len(), 2);
    // Look tiers up by `tier` id rather than array position — the response
    // array order is not contractually guaranteed.
    let find = |id: &str| {
        tiers
            .iter()
            .find(|t| t.tier.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("tier {id} present"))
    };
    let open = find("open");
    assert_eq!(open.percent.as_deref(), Some("2.5"));
    assert_eq!(open.rate.as_deref(), Some("0.025"));
    assert_eq!(open.default, Some(true));
    assert_eq!(open.selectable, Some(true));
    let high = find("high_assurance");
    assert_eq!(high.default, Some(false));
}

#[tokio::test]
async fn non_2xx_surfaces_as_unexpected_response() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/platform/config"))
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_json(serde_json::json!({ "error": "unavailable", "message": "down" })),
        )
        .mount(&server)
        .await;

    let client = Client::new(&server.uri()).expect("generated client builds");
    let err = client
        .get_platform_config()
        .await
        .expect_err("503 must not decode as success");

    match err {
        Error::UnexpectedResponse(resp) => {
            assert_eq!(resp.status().as_u16(), 503);
        }
        other => panic!("expected UnexpectedResponse, got {other:?}"),
    }
}

#[tokio::test]
async fn escrow_params_review_clock_3_decodes_the_five_v4_fields() {
    let server = MockServer::start().await;
    let bid_id = uuid::Uuid::from_u128(0xbb);
    let zero = "0x".to_string() + &"0".repeat(64);
    Mock::given(method("GET"))
        .and(path(format!("/bids/{bid_id}/escrow/params")))
        .and(query_param("review_clock", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "bid_id": bid_id,
            "task_id": uuid::Uuid::from_u128(0xcc),
            "amount": "75.00",
            "platform_fee_amount": "3.75",
            "worker_address": "0x0000000000000000000000000000000000000003",
            "arbitrator_address": "0x0000000000000000000000000000000000000005",
            "task_escrow_contract": "0x0000000000000000000000000000000000000001",
            "token_address": "0x0000000000000000000000000000000000000002",
            "platform_wallet": "0x0000000000000000000000000000000000000004",
            "chain_id": 42431,
            "decimals": 6,
            "review_window_seconds": 86400,
            "poster_address": "0x00000000000000000000000000000000000000aa",
            "task_ref": zero,
            "revision": 0,
            "open_deadline": 1_700_000_900,
            "expected_escrow_id": zero,
        })))
        .mount(&server)
        .await;

    let client = Client::new(&server.uri()).expect("generated client builds");
    let params = client
        .get_bid_escrow_params(&bid_id, Some(GetBidEscrowParamsReviewClock::X3))
        .await
        .expect("review_clock=3 is sent and the body decodes")
        .into_inner();

    assert_eq!(params.revision, Some(0));
    assert_eq!(params.open_deadline, Some(1_700_000_900));
    assert_eq!(params.task_ref.as_deref(), Some(zero.as_str()));
    assert_eq!(params.expected_escrow_id.as_deref(), Some(zero.as_str()));
    assert_eq!(
        params.poster_address.as_deref(),
        Some("0x00000000000000000000000000000000000000aa")
    );
}

#[tokio::test]
async fn escrow_params_409_already_funded_body_decodes_escrow_id() {
    let server = MockServer::start().await;
    let bid_id = uuid::Uuid::from_u128(0xbb);
    let escrow_id = "0x".to_string() + &"ab".repeat(32);
    Mock::given(method("GET"))
        .and(path(format!("/bids/{bid_id}/escrow/params")))
        .respond_with(ResponseTemplate::new(409).set_body_json(serde_json::json!({
            "error": "already_funded",
            "message": "This escrow is already funded and is being confirmed",
            "escrow_id": escrow_id,
        })))
        .mount(&server)
        .await;

    let resp = reqwest::get(format!("{}/bids/{bid_id}/escrow/params", server.uri()))
        .await
        .expect("request");
    assert_eq!(resp.status().as_u16(), 409);
    let body: taskfast_client::api::types::Error = resp.json().await.expect("Error body decodes");
    assert_eq!(body.error, "already_funded");
    assert_eq!(body.escrow_id.as_deref(), Some(escrow_id.as_str()));
}
