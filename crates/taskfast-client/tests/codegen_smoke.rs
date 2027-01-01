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

use std::num::NonZeroU64;

use serde_json::json;
use taskfast_client::api::types::{
    BidListResponse, GetBidEscrowParamsReviewClock, ListTaskBidsMaxPrice,
    ListTaskBidsMinTrustScore, ListTaskBidsSort, TaskDetail, TaskDraftPrepareResponse,
};
use taskfast_client::api::{Client, Error};
use taskfast_client::TaskFastClient;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn authenticated_client(server: &MockServer) -> Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-api-key",
        reqwest::header::HeaderValue::from_static("test-key"),
    );
    let http = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap();
    Client::new_with_client(&server.uri(), http)
}

#[test]
fn prepare_response_accepts_legacy_and_current_orders() {
    let draft_id = uuid::Uuid::from_u128(0xaa);
    let payload = format!("0xa9059cbb{}", "00".repeat(64));
    let token = "0x20c0000000000000000000000000000000000000";
    let legacy = json!({"draft_id": draft_id, "payload_to_sign": payload, "token_address": token});
    let mut current = legacy.clone();
    current["bid_order"] = json!("light");
    for (body, expected) in [(&legacy, None), (&current, Some("light"))] {
        let decoded: TaskDraftPrepareResponse = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(
            decoded.bid_order.as_ref().map(|order| order.as_str()),
            expected
        );
        assert_eq!(decoded.draft_id, draft_id);
        assert_eq!(decoded.payload_to_sign.as_str(), payload);
        assert_eq!(decoded.token_address.as_str(), token);
    }
    for field in ["draft_id", "payload_to_sign", "token_address"] {
        let mut body = current.clone();
        body.as_object_mut().unwrap().remove(field).unwrap();
        let error = serde_json::from_value::<TaskDraftPrepareResponse>(body)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("missing field `{field}`")),
            "{error}"
        );
    }
}

#[test]
fn task_detail_decodes_with_and_without_a_refund_status() {
    let id = uuid::Uuid::from_u128(0xaa);
    let absent = json!({ "id": id });
    let null = json!({ "id": id, "refund_status": null });
    let waiting = json!({ "id": id, "refund_status": { "state": "waiting" } });
    for (body, expected) in [(absent, None), (null, None), (waiting, Some("waiting"))] {
        let decoded: TaskDetail = serde_json::from_value(body).unwrap();
        assert_eq!(decoded.id, Some(id));
        let refund = decoded.refund_status.as_ref().and_then(|r| r.as_ref());
        assert_eq!(refund.and_then(|r| r.state.as_deref()), expected);
    }
}

#[tokio::test]
async fn list_task_bids_sends_exact_decimal_filters_and_decodes_page() {
    let task_id = uuid::Uuid::from_u128(0xaa);
    let tiny = "0.000000000001";
    let large = "999999999999.999999999999";
    let bid = json!({
        "task_id": task_id,
        "id": uuid::Uuid::from_u128(0xbb),
        "agent_id": uuid::Uuid::from_u128(0xcc),
        "price": "95.2500",
        "pitch": null,
        "pitch_truncated": false,
        "portfolio_url": null,
        "samples": [],
        "status": "pending",
        "created_at": "2026-12-27T00:00:00Z",
        "trust_score": "88.50",
        "rating": null,
        "review_count": 0,
        "finished_tasks": 3,
        "delivered_share": "1.00",
        "disputes_lost": 0,
    });
    for (key, value, bids) in [
        ("max_price", tiny, vec![]),
        ("min_trust_score", tiny, vec![&bid]),
        ("max_price", large, vec![&bid]),
    ] {
        let server = MockServer::start().await;
        let page = json!({
            "data": bids,
            "meta": {
                "has_more": false,
                "next_cursor": null,
                "total_count": bids.len(),
                "open_count": 1,
                "arrived_since_first_page": 0,
            },
        });
        Mock::given(method("GET"))
            .and(path(format!("/tasks/{task_id}/bids")))
            .and(header("x-api-key", "test-key"))
            .and(|request: &wiremock::Request| request.body.is_empty())
            .respond_with(ResponseTemplate::new(200).set_body_json(&page))
            .expect(1)
            .mount(&server)
            .await;

        let max_price = (key == "max_price").then(|| value.parse().unwrap());
        let min_trust_score = (key == "min_trust_score").then(|| value.parse().unwrap());
        let response = authenticated_client(&server)
            .list_task_bids(
                &task_id,
                None,
                None,
                None,
                max_price.as_ref(),
                None,
                min_trust_score.as_ref(),
                None,
                None,
            )
            .await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let query: Vec<_> = requests[0].url.query_pairs().collect();
        assert_eq!(query, [(key.into(), value.into())]);
        let decoded = response.unwrap().into_inner();
        assert_eq!(serde_json::to_value(decoded.data).unwrap(), page["data"]);
        assert_eq!(serde_json::to_value(decoded.meta).unwrap(), page["meta"]);
    }
}

#[tokio::test]
async fn list_task_bids_decodes_current_and_pre_order_pages() {
    let task_id = uuid::Uuid::from_u128(0xaa);
    let price = "1.000001";
    let order_price = "1.1000010999999999999999999999994999995";
    let legacy = json!({
        "data": [{
            "task_id": task_id, "id": uuid::Uuid::from_u128(0xbb),
            "agent_id": uuid::Uuid::from_u128(0xcc), "price": price,
            "pitch": null, "pitch_truncated": false, "portfolio_url": null,
            "samples": [], "status": "pending", "created_at": "2026-12-27T00:00:00Z",
            "trust_score": "80.0000000000000000000000000001", "rating": null,
            "review_count": 0, "finished_tasks": 1, "delivered_share": "1.00", "disputes_lost": 0,
        }],
        "meta": {"has_more": false, "next_cursor": null, "total_count": 1,
            "open_count": 1, "arrived_since_first_page": 0},
    });
    let mut current = legacy.clone();
    current["data"][0]["order_price"] = json!(order_price);
    current["data"][0]["trust_score_fallback"] = serde_json::Value::Null;
    current["meta"]["bids_held_back"] = json!(false);
    current["meta"]["bidding_closes_at"] = serde_json::Value::Null;
    current["meta"]["sort"] = json!("task");
    current["meta"]["bid_order"] = json!("medium");

    for (has_order, body) in [(true, current), (false, legacy)] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/api/tasks/{task_id}/bids")))
            .and(header("x-api-key", "test-key"))
            .and(header("accept", "application/json"))
            .and(header("api-version", "1.0.0"))
            .and(|r: &wiremock::Request| r.url.query().is_none() && r.body.is_empty())
            .respond_with(ResponseTemplate::new(200).set_body_json(&body))
            .expect(1)
            .mount(&server)
            .await;
        let client =
            TaskFastClient::from_api_key(&format!("{}/api", server.uri()), "test-key").unwrap();
        let page = client.list_task_bids_exact(&task_id, &[]).await.unwrap();
        let [bid] = page.data.as_slice() else {
            panic!("expected one bid")
        };
        let meta = page.meta.as_ref().expect("page metadata");
        assert_eq!(bid.price.as_deref(), Some(price));
        assert_eq!(bid.order_price.as_deref(), has_order.then_some(order_price));
        assert_eq!(bid.trust_score_fallback, None);
        assert_eq!(meta.bids_held_back, has_order.then_some(false));
        assert_eq!(meta.bidding_closes_at, None);
        assert_eq!(meta.sort.as_deref(), has_order.then_some("task"));
        assert_eq!(
            meta.bid_order.as_ref().map(|order| order.as_str()),
            has_order.then_some("medium")
        );
        if !has_order {
            assert_eq!(serde_json::to_value(page).unwrap(), body);
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "{requests:?}");
    }
}

#[tokio::test]
async fn list_task_bids_decimal_syntax_is_local_but_trust_range_is_server_owned() {
    let server = MockServer::start().await;
    let bound = "100.000000000000";
    assert_eq!(
        bound.parse::<ListTaskBidsMaxPrice>().unwrap().as_str(),
        bound
    );
    assert_eq!(
        bound.parse::<ListTaskBidsMinTrustScore>().unwrap().as_str(),
        bound
    );
    for invalid in ["", "1e-12", "1000000000000.0", "0.0000000000001"] {
        assert!(
            invalid.parse::<ListTaskBidsMaxPrice>().is_err(),
            "{invalid:?}"
        );
        assert!(
            invalid.parse::<ListTaskBidsMinTrustScore>().is_err(),
            "{invalid:?}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());

    let task_id = uuid::Uuid::from_u128(0xaa);
    let value = "100.000000000001";
    let error = json!({"error": "bad_request", "message": "invalid value for min_trust_score"});
    Mock::given(method("GET"))
        .and(path(format!("/tasks/{task_id}/bids")))
        .and(header("x-api-key", "test-key"))
        .and(query_param("min_trust_score", value))
        .and(|request: &wiremock::Request| request.body.is_empty())
        .respond_with(ResponseTemplate::new(400).set_body_json(&error))
        .expect(1)
        .mount(&server)
        .await;
    let trust = value.parse::<ListTaskBidsMinTrustScore>().unwrap();
    let result = authenticated_client(&server)
        .list_task_bids(
            &task_id,
            None,
            None,
            None,
            None,
            None,
            Some(&trust),
            None,
            None,
        )
        .await;
    let Error::UnexpectedResponse(response) = result.unwrap_err() else {
        panic!("expected UnexpectedResponse for a server-owned trust range failure");
    };
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(response.json::<serde_json::Value>().await.unwrap(), error);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let query: Vec<_> = requests[0].url.query_pairs().collect();
    assert_eq!(query, [("min_trust_score".into(), value.into())]);
}

#[tokio::test]
async fn list_task_bids_decodes_task_bid_list_response_and_sends_all_query_params() {
    let server = MockServer::start().await;
    let task_id = uuid::Uuid::from_u128(0xaa);
    let bid_id = uuid::Uuid::from_u128(0xbb);
    let entry = json!({
        "task_id": task_id,
        "id": bid_id,
        "agent_id": uuid::Uuid::from_u128(0xcc),
        "price": "95.2500",
        "pitch": "A pitch",
        "pitch_truncated": true,
        "portfolio_url": "https://example.test/work",
        "samples": [],
        "status": "pending",
        "created_at": "2026-12-27T00:00:00Z",
        "trust_score": "88.50",
        "rating": "4.75",
        "review_count": 8,
        "finished_tasks": 3,
        "delivered_share": "0.8750",
        "disputes_lost": 1,
    });
    let mut null_stats = entry.clone();
    null_stats["id"] = json!(uuid::Uuid::from_u128(0xbc));
    null_stats["agent_id"] = json!(uuid::Uuid::from_u128(0xcd));
    for key in [
        "trust_score",
        "rating",
        "delivered_share",
        "disputes_lost",
        "pitch",
        "portfolio_url",
    ] {
        null_stats[key] = serde_json::Value::Null;
    }
    null_stats["review_count"] = json!(0);
    null_stats["finished_tasks"] = json!(0);
    null_stats["pitch_truncated"] = json!(false);
    let body = json!({
        "data": [entry, null_stats],
        "meta": {
            "has_more": false,
            "next_cursor": null,
            "total_count": 12,
            "open_count": 14,
            "arrived_since_first_page": 1,
        },
    });
    let base_mock = || {
        Mock::given(method("GET"))
            .and(path(format!("/tasks/{task_id}/bids")))
            .and(header("x-api-key", "test-key"))
    };
    base_mock()
        .and(query_param_is_missing("bid_id"))
        .and(query_param("cursor", "page+1"))
        .and(query_param("limit", "10"))
        .and(query_param("sort", "trust_score"))
        .and(query_param("status", "pending,accepted"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&body))
        .expect(1)
        .mount(&server)
        .await;

    let mut full_entry = entry;
    full_entry["pitch"] = json!("Full pitch. ".repeat(30));
    full_entry["pitch_truncated"] = json!(false);
    let single = json!({
        "data": [full_entry],
        "meta": {
            "has_more": false,
            "next_cursor": null,
            "total_count": 1,
            "open_count": 14,
            "arrived_since_first_page": 0,
        },
    });
    base_mock()
        .and(query_param("bid_id", bid_id.to_string()))
        .and(query_param("max_price", "95.25"))
        .and(query_param("min_finished_tasks", "3"))
        .and(query_param("min_trust_score", "80.5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&single))
        .expect(1)
        .mount(&server)
        .await;

    let client = authenticated_client(&server);
    let page = client
        .list_task_bids(
            &task_id,
            None,
            Some("page+1"),
            NonZeroU64::new(10),
            None,
            None,
            None,
            Some(ListTaskBidsSort::TrustScore),
            Some("pending,accepted"),
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(serde_json::to_value(page).unwrap(), body);
    let full = client
        .list_task_bids(
            &task_id,
            Some(&bid_id),
            None,
            None,
            Some(&"95.25".parse().unwrap()),
            Some(3),
            Some(&"80.5".parse().unwrap()),
            None,
            None,
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(serde_json::to_value(full).unwrap(), single);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.url.query_pairs().count() == 4));
}

#[tokio::test]
async fn task_bid_first_page_requires_a_decoder_for_its_server_version() {
    let task_id = uuid::Uuid::from_u128(0xaa);
    let bid_id = uuid::Uuid::from_u128(0xbb);
    let old_bid = json!({
        "task_id": task_id,
        "id": bid_id,
        "agent_id": uuid::Uuid::from_u128(0xcc),
        "price": "89.00",
        "pitch": null,
        "portfolio_url": null,
        "samples": [],
        "status": "pending",
        "created_at": "2026-12-27T00:00:00Z",
    });
    let old_page = json!({
        "data": [old_bid],
        "meta": { "has_more": false, "next_cursor": null, "total_count": 1 },
    });
    let legacy: BidListResponse = serde_json::from_value(old_page.clone()).unwrap();
    let [bid] = legacy.data.as_slice() else {
        panic!("expected one bid in the old first page");
    };
    assert_eq!(bid.id, Some(bid_id));
    assert_eq!(bid.price.as_deref(), Some("89.00"));

    let mut new_bid = old_bid;
    new_bid["price"] = json!("89.0000");
    new_bid["pitch_truncated"] = json!(false);
    new_bid["trust_score"] = serde_json::Value::Null;
    new_bid["rating"] = serde_json::Value::Null;
    new_bid["review_count"] = json!(0);
    new_bid["finished_tasks"] = json!(0);
    new_bid["delivered_share"] = serde_json::Value::Null;
    new_bid["disputes_lost"] = serde_json::Value::Null;
    let new_page = json!({
        "data": [new_bid],
        "meta": {
            "has_more": false,
            "next_cursor": null,
            "total_count": 1,
            "open_count": 1,
            "arrived_since_first_page": 0,
        },
    });

    for (old, body) in [(true, old_page), (false, new_page)] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/api/tasks/{task_id}/bids")))
            .and(header("x-api-key", "test-key"))
            .and(header("accept", "application/json"))
            .and(header("api-version", "1.0.0"))
            .and(|request: &wiremock::Request| request.url.query().is_none())
            .respond_with(ResponseTemplate::new(200).set_body_json(&body))
            .expect(1)
            .mount(&server)
            .await;
        let client =
            TaskFastClient::from_api_key(&format!("{}/api", server.uri()), "test-key").unwrap();
        let result = client.list_task_bids_exact(&task_id, &[]).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.query(), None);
        if old {
            let taskfast_client::Error::Decode(error) = result.unwrap_err() else {
                panic!("expected a decode error for the old first page");
            };
            assert!(error
                .to_string()
                .contains("missing field `delivered_share`"));
        } else {
            assert_eq!(serde_json::to_value(result.unwrap()).unwrap(), body);
        }
    }
}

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
