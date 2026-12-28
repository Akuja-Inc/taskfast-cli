// SPDX-License-Identifier: MIT
#![doc = "Wire compatibility tests for the generated webhook union."]

use serde_json::{json, Value};
use taskfast_client::api::types::{WebhookEvent, WebhookTest, WebhookTestSuccess};

const TASK_ID: &str = "00000000-0000-0000-0000-0000000000aa";
const BIDS_URL: &str =
    "https://taskfast.example/api/tasks/00000000-0000-0000-0000-0000000000aa/bids";
const TIMESTAMP: &str = "2026-12-27T21:00:00Z";

fn auction_notice() -> Value {
    json!({
        "event": "auction_ended",
        "timestamp": TIMESTAMP,
        "event_id": "00000000-0000-0000-0000-0000000000e1",
        "task_id": TASK_ID,
        "data": {
            "task_id": TASK_ID,
            "title": "Example auction",
            "status": "open",
            "bid_count": 43,
            "bids_url": BIDS_URL,
        },
    })
}

fn read_webhook(body: &Value) -> WebhookEvent {
    serde_json::from_str(&body.to_string()).unwrap()
}

fn expect_test(webhook: WebhookEvent, event: Option<&str>) -> WebhookTest {
    let WebhookEvent::Test(test) = webhook else {
        panic!("expected Test, got {webhook:?}");
    };
    assert_eq!(test.event.as_deref(), event);
    assert_eq!(test.timestamp.unwrap().to_string(), TIMESTAMP);
    test
}

#[test]
fn auction_ended_webhook_keeps_bid_count_and_first_page_url() {
    for count in [43, 0] {
        let mut body = auction_notice();
        body["data"]["bid_count"] = json!(count);
        let webhook = read_webhook(&body);
        let WebhookEvent::AuctionEnded(ref auction) = webhook else {
            panic!("expected AuctionEnded, got {webhook:?}");
        };
        let data = auction.data.as_ref().unwrap();
        assert_eq!(data.bid_count, Some(count));
        assert_eq!(data.bids_url.as_deref(), Some(BIDS_URL));
        assert_eq!(serde_json::to_value(webhook).unwrap(), body);
    }
}

#[test]
fn test_webhook_keeps_message_and_agent_id_in_the_receipt() {
    let message = "This is a test webhook from TaskFast";
    let agent_id = uuid::Uuid::from_u128(0xcc);
    let body = json!({
        "event": "test",
        "timestamp": TIMESTAMP,
        "data": { "message": message, "agent_id": agent_id },
    });
    let receipt: WebhookTestSuccess = serde_json::from_str(
        &json!({
            "success": true,
            "message": "Test webhook delivered successfully",
            "status_code": 200,
            "delivered_payload": body,
        })
        .to_string(),
    )
    .unwrap();
    for webhook in [read_webhook(&body), receipt.delivered_payload.unwrap()] {
        let data = expect_test(webhook, Some("test")).data.unwrap();
        assert_eq!(data.message.as_deref(), Some(message));
        assert_eq!(data.agent_id, Some(agent_id));
    }
}

#[test]
fn unknown_webhook_name_keeps_the_legacy_test_fallback() {
    let mut body = auction_notice();
    body["event"] = json!("future_notice");
    let data = expect_test(read_webhook(&body), Some("future_notice"))
        .data
        .unwrap();
    assert_eq!(data.message, None);
    assert_eq!(data.agent_id, None);
}

#[test]
fn unknown_webhook_name_keeps_the_legacy_later_variant() {
    let mut body = auction_notice();
    body["event"] = json!("future_notice");
    body["data"]["agent_id"] = json!("external-agent");
    body["data"]["pickup_deadline"] = json!("later");
    body["data"]["dispute"] = json!("external-dispute");
    let webhook = read_webhook(&body);
    let WebhookEvent::AuctionEnded(auction) = webhook else {
        panic!("expected legacy AuctionEnded, got {webhook:?}");
    };
    assert_eq!(auction.event.as_deref(), Some("future_notice"));
    let data = auction.data.unwrap();
    assert_eq!(data.bid_count, Some(43));
    assert_eq!(data.bids_url.as_deref(), Some(BIDS_URL));
}

#[test]
fn incomplete_auction_webhooks_keep_the_legacy_fallback() {
    let mut missing_event = auction_notice();
    missing_event.as_object_mut().unwrap().remove("event");
    expect_test(read_webhook(&missing_event), None);

    for required_field in ["bid_count", "bids_url"] {
        let mut body = auction_notice();
        body["data"].as_object_mut().unwrap().remove(required_field);
        expect_test(read_webhook(&body), Some("auction_ended"));
    }

    let mut malformed_count = auction_notice();
    malformed_count["data"]["bid_count"] = json!("43");
    expect_test(read_webhook(&malformed_count), Some("auction_ended"));

    let mut malformed_url = auction_notice();
    malformed_url["data"]["bids_url"] = json!("not a URI");
    expect_test(read_webhook(&malformed_url), Some("auction_ended"));

    let mut unexpected = Vec::new();
    for (parent, field) in [("", "timestamp"), ("/data", "task_id"), ("/data", "status")] {
        let mut body = auction_notice();
        body.pointer_mut(parent)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(field);
        match read_webhook(&body) {
            WebhookEvent::Test(test) => assert_eq!(test.event.as_deref(), Some("auction_ended")),
            other => unexpected.push((field, other)),
        }
    }
    assert!(
        unexpected.is_empty(),
        "expected Test for each missing field, got {unexpected:?}"
    );
}
