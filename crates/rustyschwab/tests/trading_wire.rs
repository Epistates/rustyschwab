//! Order and transaction listings as they leave the client: Schwab's
//! timestamp spelling, comma-joined type lists, omitted options, and the
//! guards that stop bad requests before any bytes are sent.
mod common;

use jiff::civil::date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};

fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
    date(y, mo, d)
        .at(h, mi, s, 0)
        .to_zoned_datetime(TimeZone::UTC)
        .unwrap()
        .timestamp()
}
use common::mock_client;
use rustyschwab::Error;
use rustyschwab::types::trading::{OrderStatus, OrdersParams, TransactionType, TransactionsParams};
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// The one request the server saw, or a panic naming how many it got.
async fn only_request(server: &MockServer) -> Request {
    let mut requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "expected exactly one request: {requests:?}"
    );
    requests.pop().unwrap()
}

fn query_pairs(request: &Request) -> Vec<(String, String)> {
    request
        .url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

#[tokio::test]
async fn account_orders_send_schwab_timestamps_and_typed_status() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client(&server, false);
    Mock::given(method("GET"))
        .and(path("/trader/v1/accounts/HASH/orders"))
        .and(query_param("fromEnteredTime", "2025-01-01T00:00:00.000Z"))
        .and(query_param("toEnteredTime", "2025-01-15T16:00:00.250Z"))
        .and(query_param("maxResults", "50"))
        .and(query_param("status", "FILLED"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "orderId": 1001, "status": "FILLED", "orderLegCollection": []
        }])))
        .expect(1)
        .mount(&server)
        .await;

    let from = utc(2025, 1, 1, 0, 0, 0);
    let to = utc(2025, 1, 15, 16, 0, 0) + SignedDuration::from_millis(250);
    let orders = client
        .get_account_orders(
            "HASH",
            &OrdersParams {
                max_results: Some(50),
                status: Some(OrderStatus::Filled),
                ..OrdersParams::new(from, to)
            },
        )
        .await
        .unwrap();
    assert_eq!(orders[0].order_id.as_deref(), Some("1001"));
    assert_eq!(orders[0].status, Some(OrderStatus::Filled));
}

#[tokio::test]
async fn all_orders_omit_unset_options() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client(&server, false);
    Mock::given(method("GET"))
        .and(path("/trader/v1/orders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&server)
        .await;

    let from = utc(2025, 1, 1, 0, 0, 0);
    let to = from + SignedDuration::from_hours(30 * 24);
    client
        .get_all_orders(&OrdersParams::new(from, to))
        .await
        .unwrap();

    let pairs = query_pairs(&only_request(&server).await);
    let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["fromEnteredTime", "toEnteredTime"], "{pairs:?}");
}

#[tokio::test]
async fn transactions_join_types_with_commas() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client(&server, false);
    Mock::given(method("GET"))
        .and(path("/trader/v1/accounts/HASH/transactions"))
        .and(query_param("startDate", "2025-01-01T00:00:00.000Z"))
        .and(query_param("endDate", "2025-01-31T00:00:00.000Z"))
        .and(query_param("types", "TRADE"))
        .and(query_param("symbol", "AAPL"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "activityId": 1, "type": "TRADE", "transferItems": [] },
            { "activityId": 2, "type": "TRADE", "transferItems": [] }
        ])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/trader/v1/accounts/HASH/transactions"))
        .and(query_param("startDate", "2025-01-01T00:00:00.000Z"))
        .and(query_param("endDate", "2025-01-31T00:00:00.000Z"))
        .and(query_param("types", "DIVIDEND_OR_INTEREST"))
        .and(query_param("symbol", "AAPL"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "activityId": 2, "type": "TRADE", "transferItems": [] },
            { "activityId": 3, "type": "DIVIDEND_OR_INTEREST", "transferItems": [] }
        ])))
        .expect(1)
        .mount(&server)
        .await;

    let start = utc(2025, 1, 1, 0, 0, 0);
    let transactions = client
        .get_transactions(
            "HASH",
            &TransactionsParams {
                symbol: Some("AAPL".into()),
                ..TransactionsParams::new(
                    start,
                    start + SignedDuration::from_hours(30 * 24),
                    [TransactionType::Trade, TransactionType::DividendOrInterest],
                )
            },
        )
        .await
        .unwrap();
    assert_eq!(transactions.len(), 3);
    assert_eq!(transactions[0].type_, Some(TransactionType::Trade));
    assert_eq!(
        transactions[2].type_,
        Some(TransactionType::DividendOrInterest)
    );
}

#[tokio::test]
async fn invalid_listing_params_never_reach_the_server() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client(&server, false);
    let earlier = utc(2025, 1, 1, 0, 0, 0);
    let later = earlier + SignedDuration::from_hours(24);

    assert!(matches!(
        client
            .get_account_orders("HASH", &OrdersParams::new(later, earlier))
            .await,
        Err(Error::Validation(_))
    ));
    assert!(matches!(
        client
            .get_all_orders(&OrdersParams {
                max_results: Some(0),
                ..OrdersParams::new(earlier, later)
            })
            .await,
        Err(Error::Validation(_))
    ));
    assert!(matches!(
        client
            .get_transactions("HASH", &TransactionsParams::new(earlier, later, []))
            .await,
        Err(Error::Validation(_))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// A preview carries the tag placement would send, so it judges the order
/// Schwab will see; a caller's own tag is kept.
#[tokio::test]
async fn previews_are_tagged_as_placement_would_tag_them() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client(&server, false);
    Mock::given(method("POST"))
        .and(path("/trader/v1/accounts/HASH/previewOrder"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "orderStrategy": {"status": "ACCEPTED"}
        })))
        .mount(&server)
        .await;
    let mut order: rustyschwab::types::trading::OrderRequest = serde_json::from_value(json!({
        "orderType": "LIMIT", "session": "NORMAL", "duration": "DAY",
        "orderStrategyType": "SINGLE", "price": "1.00",
        "orderLegCollection": [{"instruction": "BUY", "quantity": 1,
            "instrument": {"symbol": "AAPL", "assetType": "EQUITY"}}]
    }))
    .unwrap();
    client.preview_order("HASH", &order).await.unwrap();
    order.tag = Some("desk-7".into());
    client.preview_order("HASH", &order).await.unwrap();
    let tags: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            body["tag"].as_str().unwrap().to_owned()
        })
        .collect();
    assert!(tags[0].starts_with("rs-"), "{tags:?}");
    assert_eq!(tags[1], "desk-7");
}
