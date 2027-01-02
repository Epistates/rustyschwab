//! Response handling bounds: what the transport reads, keeps and prints.

mod common;

use common::{mock_client, mock_client_with};
use rustyschwab::Error;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// An unrecognised error body is kept (bounded) for trusted callers but
/// never printed: a proxy page or new error shape can echo request data.
#[tokio::test]
async fn unrecognised_error_bodies_stay_out_of_display_and_are_bounded() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client(&server, false);
    let body = format!("SECRET-MARKER {}", "x".repeat(64 * 1024));
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(418).set_body_string(body))
        .mount(&server)
        .await;
    let error = client.get_quotes(&["AAPL"]).await.unwrap_err();
    assert!(!error.to_string().contains("SECRET-MARKER"), "{error}");
    match error {
        Error::Http { message, .. } => {
            assert!(message.len() <= 16 * 1024, "kept {} bytes", message.len());
        }
        other => panic!("expected Error::Http, got {other:?}"),
    }
}

#[tokio::test]
async fn small_error_bodies_are_kept_for_callers() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client(&server, false);
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(418).set_body_string("teapot"))
        .mount(&server)
        .await;
    match client.get_quotes(&["AAPL"]).await.unwrap_err() {
        Error::Http { message, .. } => assert_eq!(message, "teapot"),
        other => panic!("expected Error::Http, got {other:?}"),
    }
}

/// A server-directed wait is honoured only up to five minutes.
#[tokio::test]
async fn retry_after_is_clamped() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client_with(&server, false, |config| {
        config.client.retry.max_retries = 0;
    });
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "86400"))
        .mount(&server)
        .await;
    match client.get_quotes(&["AAPL"]).await.unwrap_err() {
        Error::RateLimit { retry_after } => assert_eq!(retry_after, 300),
        other => panic!("expected Error::RateLimit, got {other:?}"),
    }
}

#[tokio::test]
async fn quotes_reject_commas_and_single_quote_refuses_ambiguous_multi_entry() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client(&server, false);
    assert!(matches!(
        client.get_quotes(&["AAPL,MSFT"]).await,
        Err(Error::InvalidParameter(_))
    ));

    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "MSFT": {"symbol": "MSFT"},
            "GOOG": {"symbol": "GOOG"}
        })))
        .mount(&server)
        .await;
    assert!(matches!(
        client.get_quote("AAPL").await,
        Err(Error::Api { code, .. }) if code == "NOT_FOUND"
    ));
}

#[tokio::test]
async fn deadline_expired_during_429_wait_does_not_open_circuit_breaker() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client_with(&server, false, |config| {
        config.client.timeout = std::time::Duration::from_millis(250);
        config.client.retry.max_retries = 3;
        config.client.circuit_breaker.failure_threshold = 1;
    });
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "10"))
        .mount(&server)
        .await;
    let err = client.get_quotes(&["AAPL"]).await.unwrap_err();
    assert!(matches!(
        err,
        Error::RateLimit { .. } | Error::Timeout { .. }
    ));
    assert_eq!(
        client.circuit_state(),
        rustyschwab::circuit_breaker::CircuitState::Closed
    );
}

#[tokio::test]
async fn headerless_429_reports_zero_and_explicit_zero_reports_one() {
    let server = MockServer::start().await;
    let (client, _dir, _) = mock_client_with(&server, false, |config| {
        config.client.retry.max_retries = 0;
    });
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .with_priority(2)
        .mount(&server)
        .await;
    match client.get_quotes(&["AAPL"]).await.unwrap_err() {
        Error::RateLimit { retry_after } => assert_eq!(retry_after, 0),
        other => panic!("expected Error::RateLimit {{ retry_after: 0 }}, got {other:?}"),
    }
    match client.get_quotes(&["AAPL"]).await.unwrap_err() {
        Error::RateLimit { retry_after } => assert_eq!(retry_after, 1),
        other => panic!("expected Error::RateLimit {{ retry_after: 1 }}, got {other:?}"),
    }
}
