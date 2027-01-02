//! Regression tests for the enterprise audit: assert safe observable behavior.
mod common;

use common::mock_client as client;
use rustyschwab::auth::{FileTokenStore, TokenStore, TokenStoreKind};
use rustyschwab::circuit_breaker::{CircuitBreaker, CircuitState};
use rustyschwab::config::CircuitBreakerConfig;
use rustyschwab::types::{
    Decimal,
    accounts::Account,
    trading::{Order, OrderDuration, OrderInstruction, OrderRequest, OrderRequestLeg},
};
use rustyschwab::{Error, SchwabClient, SchwabConfig};
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn ambiguous_order_submission_is_never_replayed_and_blocks_until_reconciled() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/trader/v1/accounts/hash/orders"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let (client, _dir, _) = client(&server, false);
    let order = limit_order();
    let error = client.place_order("hash", &order).await.unwrap_err();
    assert!(matches!(error, Error::SubmissionUnknown { .. }));
    assert!(matches!(
        client.place_order("hash", &order).await,
        Err(Error::ReconciliationRequired { .. })
    ));
    let records = client.order_journal().records().await.unwrap();
    assert_eq!(records.len(), 1);
    assert!(records[0].outcome.is_none());
    server.verify().await;
}

#[tokio::test]
async fn rejected_unexpired_token_is_refreshed_once() {
    use wiremock::matchers::header;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/trader/v1/accounts/accountNumbers"))
        .and(header("authorization", "Bearer old_access"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(serde_json::json!({"errors":[{"title":"Unauthorized"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(header("authorization", "Bearer new_access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/oauth/token")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"access_token":"new_access","token_type":"Bearer","expires_in":1800}))).expect(1).mount(&server).await;
    let (client, _dir, _) = client(&server, false);
    assert!(client.get_account_numbers().await.unwrap().is_empty());
    server.verify().await;
}

#[tokio::test]
async fn refresh_preserves_original_refresh_token_expiry() {
    let server = MockServer::start().await;
    Mock::given(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token":"new_access", "token_type":"Bearer", "expires_in":1800
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (client, dir, old) = client(&server, true);
    client.auth_manager().ensure_valid_tokens().await.unwrap();
    let new = FileTokenStore::new(dir.path().join("tokens.json"))
        .load()
        .unwrap();
    assert_eq!(old.refresh_token().unwrap(), new.refresh_token().unwrap());
    assert_eq!(
        new.refresh_token_expires_at.unwrap().as_second(),
        old.refresh_token_expires_at.unwrap().as_second()
    );
}

/// A refresh token in its last hour still refreshes the access token, so
/// calls keep working until it expires; only then is a new authorization
/// required, and Schwab is not asked.
#[tokio::test]
async fn a_refresh_token_refreshes_until_it_expires() {
    let server = MockServer::start().await;
    Mock::given(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token":"new_access", "token_type":"Bearer", "expires_in":1800
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (client, dir, mut tokens) = client(&server, true);
    let store = FileTokenStore::new(dir.path().join("tokens.json"));
    tokens.refresh_token_expires_at =
        Some(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(20 * 60));
    store.save(&tokens).unwrap();
    client.auth_manager().ensure_valid_tokens().await.unwrap();
    assert_eq!(
        client.auth_manager().get_access_token().await.unwrap(),
        "new_access"
    );

    let mut expired = store.load().unwrap();
    expired.expires_at = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(60);
    expired.refresh_token_expires_at =
        Some(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(60));
    expired.issued_at += jiff::SignedDuration::from_secs(1);
    store.save(&expired).unwrap();
    let error = client
        .auth_manager()
        .ensure_valid_tokens()
        .await
        .unwrap_err();
    assert!(error.requires_reauthorization(), "{error}");
    server.verify().await;
}

#[tokio::test]
async fn default_breaker_recovers_after_sequential_successful_probes() {
    let breaker = CircuitBreaker::new(CircuitBreakerConfig {
        open_duration: Duration::ZERO,
        ..Default::default()
    });
    for _ in 0..5 {
        let _ = breaker
            .call(|| async { Err::<(), _>(Error::ConnectionClosed) })
            .await;
    }
    assert_eq!(breaker.state(), CircuitState::HalfOpen);
    assert!(breaker.call(|| async { Ok(()) }).await.is_ok());
    assert!(breaker.call(|| async { Ok(()) }).await.is_ok());
    for _ in 0..10 {
        assert!(breaker.call(|| async { Ok(()) }).await.is_ok());
    }
    assert_eq!(breaker.state(), CircuitState::Closed);
}

#[test]
fn numeric_order_ids_and_good_till_cancel_are_supported() {
    let mut value = serde_json::to_value(Order::default()).unwrap();
    value["orderId"] = 123456789.into();
    assert_eq!(
        serde_json::from_value::<Order>(value.clone())
            .unwrap()
            .order_id
            .as_deref(),
        Some("123456789")
    );
    value.as_object_mut().unwrap().remove("orderId");
    value["duration"] = "GOOD_TILL_CANCEL".into();
    assert!(serde_json::from_value::<Order>(value).is_ok());
    assert_eq!(
        serde_json::to_value(OrderDuration::Gtc).unwrap(),
        "GOOD_TILL_CANCEL"
    );
}

#[test]
fn account_type_is_retained() {
    let account: Account = serde_json::from_value(
        serde_json::json!({"securitiesAccount":{"accountNumber":"123", "type":"MARGIN"}}),
    )
    .unwrap();
    assert_eq!(
        account.securities_account.account_type.as_deref(),
        Some("MARGIN")
    );
}

#[tokio::test]
async fn search_and_movers_use_broker_wire_values() {
    use rustyschwab::types::market_data::{MoverIndex, MoverSort, Projection};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&server)
        .await;
    let (client, _dir, _) = client(&server, false);
    let _ = client
        .search_instruments("AAPL", Projection::SymbolSearch)
        .await;
    let _ = client
        .get_movers(MoverIndex::Dji, Some(MoverSort::PercentChangeUp), None)
        .await;
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests[0]
            .url
            .query()
            .unwrap()
            .contains("projection=symbol-search")
    );
    assert!(
        requests[1]
            .url
            .query()
            .unwrap()
            .contains("sort=PERCENT_CHANGE_UP")
    );
}

#[test]
fn option_and_fundamental_reference_shapes_preserve_risk_data() {
    use rustyschwab::types::market_data::{
        ExpirationChainResponse, OptionContract, QuotesResponse,
    };
    let option = serde_json::json!({"putCall":"CALL","symbol":"AAPL  241018C00020000","strikePrice":20.0,"expirationDate":"2024-10-18T20:00:00.000+00:00","multiplier":100.0,"delta":1.0,"inTheMoney":true,"futureField":17});
    let contract: OptionContract = serde_json::from_value(option).unwrap();
    assert_eq!(contract.greeks.delta, Some(1.0));
    assert_eq!(contract.multiplier, Some(100.0));
    assert_eq!(contract.is_in_the_money, Some(true));
    assert_eq!(contract.extra["futureField"], 17);
    let expiration: ExpirationChainResponse =
        serde_json::from_value(serde_json::json!({"expirationList":[]})).unwrap();
    assert!(expiration.expirations.is_empty());
    let quotes: QuotesResponse = serde_json::from_value(serde_json::json!({"AAPL":{"symbol":"AAPL","fundamental":{"divPayDate":"2024-08-15T04:00:00Z"}}})).unwrap();
    assert_eq!(
        quotes.quotes["AAPL"]
            .fundamental
            .as_ref()
            .unwrap()
            .div_pay_date
            .as_deref(),
        Some("2024-08-15T04:00:00Z")
    );
}

#[test]
fn structured_errors_preserve_http_status() {
    use rustyschwab::error::parse_api_error;
    let body = r#"{"errors":[{"id":"upstream","title":"failed","detail":"try later"}]}"#;
    assert!(parse_api_error(reqwest::StatusCode::SERVICE_UNAVAILABLE, body).is_retryable());
    assert!(parse_api_error(reqwest::StatusCode::UNAUTHORIZED, body).is_auth_error());
}

fn limit_order() -> OrderRequest {
    OrderRequest::limit(
        OrderRequestLeg::equity(OrderInstruction::Buy, "AAPL", 1),
        Decimal::from(10),
    )
}

/// An order for no shares is an invalid parameter, refused before anything
/// is journaled or sent, so no order for nothing can be working at the
/// broker through this SDK.
#[tokio::test]
async fn an_order_for_no_shares_is_refused_before_it_is_sent() {
    let server = MockServer::start().await;
    let (client, _dir, _) = client(&server, false);
    let mut order = limit_order();
    order.order_leg_collection[0].quantity = Decimal::ZERO;
    let refused = client.place_order("hash", &order).await.unwrap_err();
    assert_eq!(refused.kind(), rustyschwab::ErrorKind::InvalidParameter);
    assert!(
        refused.to_string().contains("quantity must be positive"),
        "{refused}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(client.order_journal().records().await.unwrap().is_empty());
}

/// A caller that stops waiting abandons only the answer: the submission
/// still runs to its outcome, so the account is not left blocked behind an
/// intent nobody will finish.
#[tokio::test]
async fn an_abandoned_submission_still_records_its_outcome() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/trader/v1/accounts/hash/orders"))
        .respond_with(
            ResponseTemplate::new(201)
                .insert_header(
                    "Location",
                    "https://api.schwabapi.com/trader/v1/accounts/hash/orders/4242",
                )
                .set_delay(Duration::from_millis(300)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (client, _dir, _) = client(&server, false);
    let submission = tokio::spawn({
        let client = client.clone();
        async move { client.place_order("hash", &limit_order()).await }
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while server.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    submission.abort();
    let journal = client.order_journal();
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(outcome) = journal.records().await.unwrap()[0].outcome.clone() {
                return outcome;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        rustyschwab::execution::SubmissionOutcome::Accepted { order_id: Some(id) } if id == "4242"
    ));
    assert!(journal.records().await.unwrap()[0].armed);
    server.verify().await;
}

/// A caller that stops waiting during the client's first-use setup abandons
/// only its wait: the setup runs to its end and is kept, so the next call
/// does not start it again.
#[tokio::test]
async fn an_abandoned_first_call_still_finishes_the_setup() {
    let server = MockServer::start().await;
    let (client, _dir, _) = client(&server, false);
    // Another connection holds the state file's write lock, as a slow disk
    // holds a commit: the setup's write starts and waits inside SQLite.
    let blocker = rusqlite::Connection::open(client.order_journal().database().path()).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), client.init())
            .await
            .is_err()
    );
    blocker.execute_batch("ROLLBACK").unwrap();
    // Nobody is waiting for the setup now, and it finishes all the same.
    let marked = || {
        blocker
            .query_row(
                "SELECT COUNT(*) FROM meta WHERE key='execution_mode'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            == 1
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while !marked() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the abandoned setup never finished");
    // It is kept: the client is ready without writing again, so another
    // writer holding the file does not hold it up.
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let ready = client.init().await;
    blocker.execute_batch("ROLLBACK").unwrap();
    ready.unwrap();
}

/// A live client refuses a state file that belongs to the paper venue,
/// whether the file says so by its mode or by holding a paper configuration.
#[tokio::test]
async fn a_live_client_refuses_a_paper_state_file() {
    let server = MockServer::start().await;
    for (key, value) in [("execution_mode", "paper"), ("paper_config", "{}")] {
        let (client, _dir, _) = client(&server, false);
        rusqlite::Connection::open(client.order_journal().database().path())
            .unwrap()
            .execute("INSERT INTO meta VALUES(?1,?2)", [key, value])
            .unwrap();
        let error = client.init().await.unwrap_err();
        assert!(
            matches!(&error, Error::Config(message) if message.contains("paper execution state")),
            "{key}: {error:?}"
        );
    }
}

#[tokio::test]
async fn cancelled_submission_remains_pending_on_restart() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/trader/v1/accounts/hash/orders"))
        .respond_with(ResponseTemplate::new(201).set_delay(Duration::from_secs(10)))
        .expect(1)
        .mount(&server)
        .await;
    let (client, _dir, _) = client(&server, false);
    let submission = tokio::spawn({
        let client = client.clone();
        async move { client.place_order("hash", &limit_order()).await }
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while server.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    submission.abort();
    assert!(submission.await.unwrap_err().is_cancelled());
    let restarted =
        rustyschwab::execution::OrderJournal::new(client.order_journal().path().to_owned());
    let records = restarted.records().await.unwrap();
    assert!(records[0].outcome.is_none());
    assert!(
        restarted
            .begin("hash", "place_order", serde_json::json!({}))
            .await
            .is_err()
    );
    restarted
        .finish(
            &records[0].attempt_id,
            rustyschwab::execution::SubmissionOutcome::Reconciled {
                evidence: "Synthetic broker lookup confirmed rejection".into(),
            },
        )
        .await
        .unwrap();
    assert!(
        restarted
            .begin("hash", "place_order", serde_json::json!({}))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn cancelled_half_open_probe_releases_slot() {
    let breaker = CircuitBreaker::new(CircuitBreakerConfig {
        failure_threshold: 1,
        open_duration: Duration::ZERO,
        ..Default::default()
    });
    let _ = breaker
        .call(|| async { Err::<(), _>(Error::ConnectionClosed) })
        .await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(1),
            breaker.call(std::future::pending::<Result<(), Error>>)
        )
        .await
        .is_err()
    );
    for _ in 0..3 {
        breaker.call(|| async { Ok(()) }).await.unwrap();
    }
    assert_eq!(breaker.state(), CircuitState::Closed);
}

/// A `Retry-After` that outlasts the request deadline is not waited out
/// into a timeout: the caller hears the rate limit, at once.
#[tokio::test]
async fn a_retry_after_past_the_deadline_is_reported_as_the_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "60"))
        .expect(1)
        .mount(&server)
        .await;
    let (_, dir, _) = client(&server, false);
    let mut config = SchwabConfig::default();
    config.oauth.app_key = "k".repeat(32);
    config.oauth.app_secret = "s".repeat(16);
    config.oauth.token_store_kind = TokenStoreKind::File;
    config.oauth.tokens_file = dir.path().join("tokens.json");
    config.oauth.auto_refresh = false;
    config.client.base_url = server.uri();
    // The deadline also covers the durable quota reservation, so it leaves
    // room for a slow disk. Had the client waited for the 60 s Retry-After,
    // it would have reached this deadline and reported a timeout, after the
    // outer 5 s bound had already failed the test.
    config.client.timeout = Duration::from_secs(10);
    config.streaming = None;
    let client = SchwabClient::new(config).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), client.get_account_numbers())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(error, Error::RateLimit { retry_after: 60 }),
        "{error:?}"
    );
}

/// A deadline that falls while an attempt is in flight is a timeout, and
/// the error of the last attempt that finished is its cause.
///
/// The request budget admits one request a second, so the second and third
/// attempts each wait their turn before they are sent. The third goes out two
/// seconds in, and the five-second deadline falls well before the transport's
/// own request timeout (also five seconds, from the send) does.
#[tokio::test]
async fn a_deadline_during_an_attempt_keeps_the_last_failure_as_the_cause() {
    use std::error::Error as _;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .with_priority(1)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(120)))
        .with_priority(2)
        .mount(&server)
        .await;
    let (client, _dir, _) = common::mock_client_with(&server, false, slow_budget(5));
    let error = client.get_account_numbers().await.unwrap_err();
    assert!(
        matches!(error, Error::Timeout { duration: 5, .. }),
        "{error:?}"
    );
    assert_eq!(error.to_string(), "Timeout occurred after 5 seconds");
    let Error::Timeout {
        source: Some(cause),
        ..
    } = &error
    else {
        panic!("the failed attempts are the cause: {error:?}");
    };
    assert!(
        matches!(&**cause, Error::Http { status, .. } if status.as_u16() == 503),
        "{cause:?}"
    );
    assert_eq!(
        error.source().map(ToString::to_string),
        Some(cause.to_string())
    );
    server.verify().await;
}

/// With no attempt finished there is nothing to blame: the timeout has no
/// cause. An earlier call has used the budget's one request of burst, so the
/// attempt waits a second for its turn and the two-second deadline falls
/// well before the transport's own timeout.
#[tokio::test]
async fn a_deadline_during_the_first_attempt_has_no_cause() {
    use std::error::Error as _;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(120)))
        .with_priority(2)
        .mount(&server)
        .await;
    let (client, _dir, _) = common::mock_client_with(&server, false, slow_budget(2));
    assert!(client.get_account_numbers().await.unwrap().is_empty());
    let error = client.get_account_numbers().await.unwrap_err();
    assert!(
        matches!(error, Error::Timeout { duration: 2, .. }),
        "{error:?}"
    );
    assert!(error.source().is_none(), "{error:?}");
}

/// A deadline of `seconds`, two retries, and a request budget of one request
/// a second with no burst to spare.
fn slow_budget(seconds: u64) -> impl FnOnce(&mut SchwabConfig) {
    move |config| {
        config.client.timeout = Duration::from_secs(seconds);
        config.client.retry.max_retries = 2;
        config.client.rate_limit.enabled = true;
        config.client.rate_limit.requests_per_second = 1;
        config.client.rate_limit.burst_size = 1;
    }
}

/// The client's state is opened when it is built: the file exists before the
/// first request, and a state location that cannot be used is the
/// constructor's error rather than the first call's.
#[test]
fn a_client_opens_its_state_when_it_is_built() {
    let config = |tokens_file: std::path::PathBuf| {
        let mut config = SchwabConfig::default();
        config.oauth.app_key = "k".repeat(32);
        config.oauth.app_secret = "s".repeat(16);
        config.oauth.token_store_kind = TokenStoreKind::File;
        config.oauth.tokens_file = tokens_file;
        config.oauth.auto_refresh = false;
        config.streaming = None;
        config
    };
    let dir = tempfile::tempdir().unwrap();
    let client = SchwabClient::new(config(dir.path().join("tokens.json"))).unwrap();
    assert!(client.order_journal().path().exists());

    // A regular file where the state's directory would be.
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, b"").unwrap();
    let error = SchwabClient::new(config(blocker.join("tokens.json"))).unwrap_err();
    // The state directory cannot be created under a file.
    assert!(matches!(error, Error::Io(_)), "{error:?}");
}

#[tokio::test]
async fn concurrent_managers_share_refresh_and_persist_rotation() {
    use rustyschwab::auth::{AuthManager, OAuthConfig};
    let server = MockServer::start().await;
    Mock::given(path("/oauth/token")).respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(30)).set_body_json(serde_json::json!({"access_token":"new_access","refresh_token":"rotated_refresh","token_type":"Bearer","expires_in":1800}))).expect(1).mount(&server).await;
    let (_, dir, old) = client(&server, true);
    let config = OAuthConfig {
        app_key: "k".repeat(32),
        app_secret: "s".repeat(16),
        token_store_kind: TokenStoreKind::File,
        tokens_file: dir.path().join("tokens.json"),
        token_url: format!("{}/oauth/token", server.uri()),
        auto_refresh: false,
        ..Default::default()
    };
    let a = AuthManager::new(config.clone()).unwrap();
    let b = AuthManager::new(config).unwrap();
    let (first, second) = tokio::join!(a.ensure_valid_tokens(), b.ensure_valid_tokens());
    first.unwrap();
    second.unwrap();
    let saved = FileTokenStore::new(dir.path().join("tokens.json"))
        .load()
        .unwrap();
    assert_eq!(saved.refresh_token().unwrap(), "rotated_refresh");
    assert_eq!(
        saved.refresh_token_expires_at.unwrap().as_second(),
        old.refresh_token_expires_at.unwrap().as_second()
    );
    assert_eq!(a.get_access_token().await.unwrap(), "new_access");
    assert_eq!(b.get_access_token().await.unwrap(), "new_access");
}

#[tokio::test]
async fn location_and_cusip_wrappers_decode_at_http_boundary() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(201)
                .insert_header("Location", "/trader/v1/accounts/hash/orders/123456"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"instruments":[{"symbol":"AAPL","cusip":"037833100","assetType":"EQUITY"}]}))).expect(1).mount(&server).await;
    let (client, _dir, _) = client(&server, false);
    assert_eq!(
        client
            .place_order("hash", &limit_order())
            .await
            .unwrap()
            .order_id
            .as_deref(),
        Some("123456")
    );
    assert_eq!(
        client.get_instrument("037833100").await.unwrap().symbol,
        "AAPL"
    );
}

#[tokio::test]
async fn approval_consumption_is_atomic_and_survives_reopening() {
    use rustyschwab::execution::{OrderJournal, SubmissionOutcome};
    let dir = tempfile::tempdir().unwrap();
    let a = OrderJournal::new(dir.path().join("audit.json"));
    let b = OrderJournal::new(a.path().to_owned());
    let (first, second) = tokio::join!(
        a.begin_once(
            "A",
            "place_order",
            serde_json::json!({}),
            Some("approved".into())
        ),
        b.begin_once(
            "B",
            "place_order",
            serde_json::json!({}),
            Some("approved".into())
        )
    );
    assert_ne!(first.is_ok(), second.is_ok());
    let id = first.or(second).unwrap();
    a.finish(&id, SubmissionOutcome::Rejected).await.unwrap();
    assert!(
        b.begin_once(
            "B",
            "place_order",
            serde_json::json!({}),
            Some("approved".into())
        )
        .await
        .is_err()
    );
}

// Re-enter the test executable to exercise OS locks across process boundaries.
#[tokio::test]
async fn journal_process_probe() {
    use rustyschwab::execution::OrderJournal;
    let local = tempfile::tempdir().unwrap();
    let path = std::env::var_os("SCHWAB_TEST_JOURNAL_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| local.path().join("probe.json"));
    let journal = OrderJournal::new(path);
    let result = journal
        .begin_once(
            "A",
            "place_order",
            serde_json::json!({}),
            Some("one-use".into()),
        )
        .await;
    assert!(result.is_ok() || matches!(result, Err(Error::Duplicate(_))));
}

#[test]
fn journal_initialization_is_serialized_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("process-journal.json");
    let spawn = || {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "journal_process_probe"])
            .env("SCHWAB_TEST_JOURNAL_PATH", &path)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut a = spawn();
    let mut b = spawn();
    assert!(a.wait().unwrap().success());
    assert!(b.wait().unwrap().success());
    let records = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(rustyschwab::execution::OrderJournal::new(path).records())
        .unwrap();
    assert_eq!(records.len(), 1);
}

/// The state file's write lock, held by a test that stands in for another
/// process that is writing: taken the moment a request reaches the mock
/// broker, so that the journal's write after the send finds the file busy.
struct HoldsStateOnRequest {
    lock_path: std::path::PathBuf,
    held: std::sync::Arc<std::sync::Mutex<Option<std::fs::File>>>,
    response: ResponseTemplate,
}
impl wiremock::Respond for HoldsStateOnRequest {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock_path)
            .unwrap();
        file.lock().unwrap();
        *self.held.lock().unwrap() = Some(file);
        self.response.clone()
    }
}

/// Submit an order whose broker answer is `response`, with the state file
/// busy from the moment the order is sent until the journal gives up on it.
async fn submit_with_the_state_busy_after_the_send(
    response: ResponseTemplate,
) -> Result<rustyschwab::types::trading::OrderSubmitResponse, Error> {
    let server = MockServer::start().await;
    let (client, _dir, _) = client(&server, false);
    let held = std::sync::Arc::new(std::sync::Mutex::new(None));
    Mock::given(method("POST"))
        .and(path("/trader/v1/accounts/hash/orders"))
        .respond_with(HoldsStateOnRequest {
            lock_path: client
                .order_journal()
                .database()
                .path()
                .with_extension("write.lock"),
            held: held.clone(),
            response,
        })
        .expect(1)
        .mount(&server)
        .await;
    let result = client.place_order("hash", &limit_order()).await;
    // The request did go out, and the lock was held for the whole write wait.
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let file = held.lock().unwrap().take().expect("the order was sent");
    file.unlock().unwrap();
    result
}

/// The journal records an accepted order after it is sent. When the state
/// file is busy for that write, the order may well be at the broker: the
/// caller must get the unknown outcome to reconcile, as it did when the
/// failure was `Storage`, never `StateBusy` ("nothing happened, retry").
#[tokio::test]
async fn a_busy_state_file_after_an_order_is_sent_is_an_unknown_submission() {
    let error =
        submit_with_the_state_busy_after_the_send(ResponseTemplate::new(201).insert_header(
            "Location",
            "https://api.schwabapi.com/trader/v1/accounts/hash/orders/4242",
        ))
        .await
        .unwrap_err();
    let Error::SubmissionUnknown { source, .. } = &error else {
        panic!("expected an unknown submission, got {error:?}");
    };
    assert!(
        matches!(**source, Error::Storage(_)),
        "the cause must not read as a busy retry: {source:?}"
    );
    assert_ne!(error.kind(), rustyschwab::ErrorKind::StateBusy);
}

/// A definite rejection is recorded after the send as well. The write that
/// cannot be made is reported as the storage failure it always was.
#[tokio::test]
async fn a_busy_state_file_after_a_rejection_is_a_storage_failure_not_a_busy_one() {
    let error = submit_with_the_state_busy_after_the_send(
        ResponseTemplate::new(400).set_body_json(serde_json::json!({"message": "Rejected"})),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, Error::Storage(_)), "{error:?}");
}

#[tokio::test]
async fn recovery_and_process_drain_close_submission_admission_before_wire() {
    let server = MockServer::start().await;
    let (client, _dir, _) = client(&server, false);
    client.suspend_submissions("stream gap");
    assert!(matches!(
        client.place_order("hash", &limit_order()).await,
        Err(Error::Suspended(_))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
    client.resume_submissions();
    assert!(!client.submissions_suspended());
    client.begin_drain();
    client.resume_submissions();
    assert!(client.clone().submissions_suspended());
    assert!(matches!(
        client.place_order("hash", &limit_order()).await,
        Err(Error::Suspended(_))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn operator_halt_survives_recovery_and_reopening() {
    let server = MockServer::start().await;
    let (client, _dir, _) = client(&server, false);
    client
        .halt_submissions("operator investigation", "verified-supervisor")
        .await
        .unwrap();
    client.suspend_submissions("stream gap");
    client.resume_submissions();
    assert!(client.operator_halt().await.unwrap().is_some());
    let reopened =
        rustyschwab::execution::OrderJournal::new(client.order_journal().path().to_owned());
    use rustyschwab::execution::ExecutionStore;
    assert!(reopened.operator_halt().await.unwrap().is_some());
    assert!(matches!(
        client.place_order("hash", &limit_order()).await,
        Err(Error::Halted(_))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
    client
        .clear_operator_halt("verified-supervisor")
        .await
        .unwrap();
    assert!(reopened.operator_halt().await.unwrap().is_none());
}

#[tokio::test]
async fn dispatch_revalidation_runs_after_quota_and_before_wire() {
    use rustyschwab::{
        coordination::{Coordinator, Lease},
        risk::RiskProvider,
        storage::StateDatabase,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    #[derive(Debug)]
    struct DelayedQuota {
        db: StateDatabase,
        waited: Arc<AtomicBool>,
    }
    #[async_trait::async_trait]
    impl Coordinator for DelayedQuota {
        async fn quota(&self, _: &str, _: u32, _: u32) -> rustyschwab::Result<Duration> {
            self.waited.store(true, Ordering::SeqCst);
            Ok(Duration::ZERO)
        }
        async fn acquire(&self, r: &str, o: &str, t: Duration) -> rustyschwab::Result<Lease> {
            self.db.acquire(r, o, t).await
        }
        async fn renew(&self, l: &Lease, t: Duration) -> rustyschwab::Result<Lease> {
            self.db.renew(l, t).await
        }
        async fn release(&self, l: &Lease) -> rustyschwab::Result<()> {
            self.db.release(l).await
        }
        async fn valid(&self, l: &Lease) -> rustyschwab::Result<bool> {
            self.db.valid(l).await
        }
    }
    struct Risk {
        waited: Arc<AtomicBool>,
        checked: Arc<AtomicBool>,
    }
    #[async_trait::async_trait]
    impl RiskProvider for Risk {
        async fn reserve(&self, _: &str, _: &str, _: &OrderRequest) -> rustyschwab::Result<()> {
            assert!(!self.waited.load(Ordering::SeqCst));
            Ok(())
        }
        async fn revalidate(
            &self,
            account: &str,
            _: &str,
            _: &OrderRequest,
        ) -> rustyschwab::Result<()> {
            assert!(self.waited.load(Ordering::SeqCst));
            self.checked.store(true, Ordering::SeqCst);
            Err(Error::BaselineStale {
                account: account.into(),
                reason: "baseline expired during wait".into(),
            })
        }
        async fn release(&self, _: &str) -> rustyschwab::Result<()> {
            Ok(())
        }
    }
    let server = MockServer::start().await;
    let (base, _dir, _) = client(&server, false);
    let mut config = rustyschwab::config::ConfigBuilder::new()
        .oauth(base.auth_manager().config().clone())
        .client(base.client_config().clone())
        .streaming(None)
        .build()
        .unwrap();
    config.client.rate_limit.enabled = true;
    let waited = Arc::new(AtomicBool::new(false));
    let checked = Arc::new(AtomicBool::new(false));
    let client = SchwabClient::new(config)
        .unwrap()
        .with_coordinator(Arc::new(DelayedQuota {
            db: base.order_journal().database().clone(),
            waited: waited.clone(),
        }))
        .unwrap()
        .with_risk_provider(Arc::new(Risk {
            waited,
            checked: checked.clone(),
        }))
        .unwrap();
    assert!(matches!(
        client.place_order("hash", &limit_order()).await,
        Err(Error::BaselineStale { account, .. }) if account == "hash"
    ));
    assert!(checked.load(Ordering::SeqCst));
    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(matches!(
        client.order_journal().records().await.unwrap()[0].outcome,
        Some(rustyschwab::execution::SubmissionOutcome::Rejected)
    ));
}

/// A risk provider that implements only what the trait requires: it keeps
/// no daily-loss control and cannot recheck an order at dispatch.
struct ReservesOnly;

#[async_trait::async_trait]
impl rustyschwab::risk::RiskProvider for ReservesOnly {
    async fn reserve(&self, _: &str, _: &str, _: &OrderRequest) -> rustyschwab::Result<()> {
        Ok(())
    }
    async fn release(&self, _: &str) -> rustyschwab::Result<()> {
        Ok(())
    }
}

/// A provider that cannot recheck an order just before it is sent fails
/// closed: the trait's defaults refuse the recheck, plain or inside a
/// gateway's dispatch fence, so nothing reaches the broker and each intent
/// resolves as refused, never armed.
#[tokio::test]
async fn a_provider_without_dispatch_revalidation_sends_nothing() {
    use rustyschwab::coordination::Coordinator;
    use std::sync::Arc;
    let server = MockServer::start().await;
    let (base, _dir, _) = client(&server, false);
    let client = base.with_risk_provider(Arc::new(ReservesOnly)).unwrap();
    let lease = client
        .order_journal()
        .database()
        .acquire("gateway", "trader", Duration::from_secs(30))
        .await
        .unwrap();
    assert!(matches!(
        client
            .place_order_fenced("hash", &limit_order(), &lease)
            .await,
        Err(Error::Config(_))
    ));
    assert!(matches!(
        client.place_order("hash", &limit_order()).await,
        Err(Error::Config(_))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
    let records = client.order_journal().records().await.unwrap();
    assert_eq!(records.len(), 2);
    for record in records {
        assert!(matches!(
            record.outcome,
            Some(rustyschwab::execution::SubmissionOutcome::Rejected)
        ));
        assert!(!record.armed);
    }
}

/// Reading the day's transfers costs a request per transfer type, and only
/// a daily-loss control needs them: reconciling for a provider that keeps
/// none reads the order list and the account, and no transactions.
#[tokio::test]
async fn reconciliation_reads_no_transfers_for_a_provider_without_a_daily_loss_control() {
    use std::sync::Arc;
    let server = MockServer::start().await;
    let (base, _dir, _) = client(&server, false);
    let client = base.with_risk_provider(Arc::new(ReservesOnly)).unwrap();
    Mock::given(path("/trader/v1/accounts/hash/orders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/trader/v1/accounts/hash"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "securitiesAccount": {"positions": [], "currentBalances": {"availableFunds": 1000}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/trader/v1/accounts/hash/transactions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .expect(0)
        .mount(&server)
        .await;
    assert!(
        client
            .reconcile_account("hash", 1)
            .await
            .unwrap()
            .reconciled
    );
    let baseline = client
        .execution_store()
        .account_state("hash")
        .await
        .unwrap()
        .unwrap()
        .snapshot;
    assert!(baseline.get("_dayNetTransfers").is_none(), "{baseline}");
    server.verify().await;
}

#[tokio::test]
async fn reconciliation_splits_full_pages_deduplicates_and_fetches_known_old_orders() {
    use rustyschwab::reconciliation::ReconciliationOptions;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let server = MockServer::start().await;
    let (client, _dir, _) = client(&server, false);
    client
        .execution_store()
        .track_order("hash", "77")
        .await
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let n = calls.clone();
    Mock::given(path("/trader/v1/accounts/hash/orders"))
        .respond_with(move |_: &wiremock::Request| {
            let values = if n.fetch_add(1, Ordering::SeqCst) == 0 {
                vec![serde_json::json!({"orderId":1,"status":"FILLED"}); 3000]
            } else {
                vec![serde_json::json!({"orderId":1,"status":"FILLED"})]
            };
            ResponseTemplate::new(200).set_body_json(values)
        })
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(path("/trader/v1/accounts/hash/orders/77"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"orderId":77,"status":"CANCELED"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/trader/v1/accounts/hash")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"securitiesAccount":{"positions":[],"currentBalances":{"availableFunds":100}}}))).expect(1).mount(&server).await;
    let report = client
        .reconcile_account_with_options(
            "hash",
            1,
            ReconciliationOptions {
                lookback_days: 2,
                max_pages: 3,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(report.reconciled);
    assert_eq!(report.orders_observed, 2);
    assert!(
        client
            .execution_store()
            .reconciliation_targets("hash")
            .await
            .unwrap()
            .is_empty()
    );
    server.verify().await;
}

#[tokio::test]
async fn reconciliation_deadline_and_missing_target_leave_account_unready() {
    use rustyschwab::reconciliation::ReconciliationOptions;
    let server = MockServer::start().await;
    let (client, _dir, _) = client(&server, false);
    Mock::given(path("/trader/v1/accounts/hash/orders"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([]))
                .set_delay(Duration::from_millis(100)),
        )
        .mount(&server)
        .await;
    assert!(
        client
            .reconcile_account_with_options(
                "hash",
                1,
                ReconciliationOptions {
                    timeout_ms: 10,
                    ..Default::default()
                }
            )
            .await
            .is_err()
    );
    assert!(
        !client
            .execution_store()
            .account_state("hash")
            .await
            .unwrap()
            .unwrap()
            .reconciled
    );
    client
        .execution_store()
        .track_order("hash", "77")
        .await
        .unwrap();
    assert!(
        client
            .reconcile_account_with_options(
                "hash",
                1,
                ReconciliationOptions {
                    timeout_ms: 1000,
                    ..Default::default()
                }
            )
            .await
            .is_err()
    );
    assert!(
        !client
            .execution_store()
            .account_state("hash")
            .await
            .unwrap()
            .unwrap()
            .reconciled
    );
}

/// Submissions for different accounts on one credential take turns on the
/// execution lease; the second waits for the first instead of failing
/// (and being journaled as refused) without reaching the broker.
#[tokio::test]
async fn concurrent_submissions_share_the_execution_lease() {
    let server = MockServer::start().await;
    for (account, delay) in [("a", 300), ("b", 0)] {
        Mock::given(method("POST"))
            .and(path(format!("/trader/v1/accounts/{account}/orders")))
            .respond_with(
                ResponseTemplate::new(201)
                    .insert_header(
                        "Location",
                        format!("https://api.schwabapi.com/trader/v1/accounts/{account}/orders/7"),
                    )
                    .set_delay(Duration::from_millis(delay)),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    let (client, _dir, _) = client(&server, false);
    let order = limit_order();
    let slow = client.place_order("a", &order);
    let fast = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.place_order("b", &order).await
    };
    let (slow, fast) = tokio::join!(slow, fast);
    assert_eq!(slow.unwrap().order_id.as_deref(), Some("7"));
    assert_eq!(fast.unwrap().order_id.as_deref(), Some("7"));
    server.verify().await;
}

/// A submission's deadline starts when its turn at the execution lease
/// comes: one that waited behind a slow neighbour still has its whole
/// timeout to hear Schwab's answer, instead of becoming `SubmissionUnknown`
/// for an order that landed.
#[tokio::test]
async fn waiting_for_the_execution_lease_does_not_shorten_the_deadline() {
    let server = MockServer::start().await;
    for account in ["a", "b"] {
        Mock::given(method("POST"))
            .and(path(format!("/trader/v1/accounts/{account}/orders")))
            .respond_with(
                ResponseTemplate::new(201)
                    .insert_header(
                        "Location",
                        format!("https://api.schwabapi.com/trader/v1/accounts/{account}/orders/7"),
                    )
                    .set_delay(Duration::from_millis(1500)),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    let (client, _dir, _) = common::mock_client_with(&server, false, |config| {
        config.client.timeout = Duration::from_secs(2);
    });
    let order = limit_order();
    let first = client.place_order("a", &order);
    let second = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.place_order("b", &order).await
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first.unwrap().order_id.as_deref(), Some("7"));
    assert_eq!(second.unwrap().order_id.as_deref(), Some("7"));
    server.verify().await;
}

/// One account's unresolved intent blocks that account, not its neighbours.
#[tokio::test]
async fn pending_submissions_are_counted_per_account() {
    let server = MockServer::start().await;
    let (client, _dir, _) = client(&server, false);
    let store = client.execution_store();
    store
        .begin_once("a", "place_order", serde_json::json!({"tag": "x"}), None)
        .await
        .unwrap();
    assert_eq!(store.pending_count().await.unwrap(), 1);
    assert_eq!(store.pending_count_for(&["a".into()]).await.unwrap(), 1);
    assert_eq!(store.pending_count_for(&["b".into()]).await.unwrap(), 0);
    let readiness = client.readiness(&["b".into()], 5000).await.unwrap();
    assert_eq!(readiness.pending_submissions, 0);
}

/// Readiness judges a baseline's age by the client's clock: an account is
/// reconciled up to and at the age asked about, and unreconciled a
/// millisecond past it or when the clock reads before the pass.
#[tokio::test]
async fn readiness_counts_a_baseline_past_its_age_to_the_millisecond() {
    use rustyschwab::clock::Clock;
    let server = MockServer::start().await;
    let clock = common::stopped_clock();
    let (client, _dir, _) =
        common::mock_client_with(&server, false, |config| config.client.clock = clock.clone());
    let reconciled_at = clock.now();
    client
        .order_journal()
        .database()
        .reconcile_snapshot(
            "A",
            1,
            reconciled_at.as_millisecond(),
            serde_json::json!({"securitiesAccount": {"positions": []}}),
            vec![],
        )
        .await
        .unwrap();
    for (age_ms, unreconciled) in [(-1, 1), (0, 0), (5_000, 0), (5_001, 1)] {
        clock.set(reconciled_at + jiff::SignedDuration::from_millis(age_ms));
        let readiness = client.readiness(&["A".into()], 5_000).await.unwrap();
        assert_eq!(readiness.unreconciled_accounts, unreconciled, "{age_ms} ms");
        assert_eq!(readiness.oldest_baseline_age_ms, Some(age_ms.max(0)));
    }
}

/// A reconciliation pass starts by the client's clock: its report and the
/// baseline it records carry that instant.
#[tokio::test]
async fn a_reconciliation_pass_starts_at_the_clients_clock() {
    use rustyschwab::clock::{Clock, ManualClock};
    let server = MockServer::start().await;
    let clock = std::sync::Arc::new(ManualClock::new(
        jiff::Timestamp::from_millisecond(1_767_628_800_123).unwrap(),
    ));
    let (client, _dir, _) =
        common::mock_client_with(&server, false, |config| config.client.clock = clock.clone());
    Mock::given(path("/trader/v1/accounts/hash/orders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    Mock::given(path("/trader/v1/accounts/hash"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "securitiesAccount": {"positions": [], "currentBalances": {"availableFunds": 100}}
        })))
        .mount(&server)
        .await;
    let report = client.reconcile_account("hash", 1).await.unwrap();
    assert!(report.reconciled);
    assert_eq!(report.started_at, clock.now().as_millisecond());
    let state = client
        .execution_store()
        .account_state("hash")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.observed_at, clock.now().as_millisecond());
}

/// After a complete pass, the order list covers only the time since it (less
/// the overlap), and a working order the list returned is not fetched again.
#[tokio::test]
async fn incremental_reconciliation_narrows_the_window_and_skips_listed_targets() {
    use rustyschwab::reconciliation::{ReconciliationOptions, SINCE_OVERLAP};
    let server = MockServer::start().await;
    let (client, _dir, _) = client(&server, false);
    // Order 5 is working and already tracked; the list will return it.
    client
        .execution_store()
        .track_order("hash", "5")
        .await
        .unwrap();
    Mock::given(path("/trader/v1/accounts/hash/orders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"orderId": 5, "status": "WORKING", "orderStrategyType": "SINGLE"}
        ])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/trader/v1/accounts/hash/orders/5"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(path("/trader/v1/accounts/hash"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "securitiesAccount": {"positions": [], "currentBalances": {"availableFunds": 100}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let since = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(1);
    let report = client
        .reconcile_account_with_options(
            "hash",
            1,
            ReconciliationOptions {
                since: Some(since),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(report.reconciled);
    assert!(report.started_at >= since.as_millisecond());
    let list = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.url.path() == "/trader/v1/accounts/hash/orders")
        .unwrap();
    let from = list
        .url
        .query_pairs()
        .find(|(k, _)| k == "fromEnteredTime")
        .unwrap()
        .1
        .into_owned();
    let from = from.parse::<jiff::Timestamp>().unwrap();
    let expected = since - SINCE_OVERLAP;
    assert!(
        (from.as_millisecond() - expected.as_millisecond()).abs() < 1000,
        "window starts {from}, expected {expected}"
    );
    server.verify().await;
}

/// The daily-loss limit needs the day's cash transfers: when reconciliation
/// cannot read them the account refuses orders, since counting them as zero
/// would let a deposit hide a loss; once they read, the deposit comes out.
#[tokio::test]
async fn the_daily_loss_limit_refuses_orders_until_transfers_can_be_read() {
    use rustyschwab::reconciliation::ReconciliationOptions;
    use rustyschwab::risk::{PortfolioLimits, PortfolioRisk, RiskProvider};
    use std::collections::HashMap;
    use std::sync::Arc;
    use wiremock::matchers::query_param;
    let server = MockServer::start().await;
    let (base, _dir, _) = common::mock_client_with(&server, false, |config| {
        config.client.clock = common::stopped_clock()
    });
    let risk = Arc::new(PortfolioRisk::new(
        base.order_journal().database().clone(),
        HashMap::from([(
            "hash".into(),
            PortfolioLimits {
                max_open_quantity: 10.into(),
                max_open_notional: 1000.into(),
                max_position_quantity: 10.into(),
                max_snapshot_age_ms: common::DEFAULT_SNAPSHOT_AGE_MS,
                max_daily_loss: Some(500.into()),
                option_multipliers: Default::default(),
            },
        )]),
    ));
    let client = base.with_risk_provider(risk.clone()).unwrap();
    Mock::given(path("/trader/v1/accounts/hash/orders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    // A thousand up on its face; nine thousand down once a 10,000 deposit
    // comes out.
    Mock::given(path("/trader/v1/accounts/hash"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "securitiesAccount": {"positions": [],
                "initialBalances": {"liquidationValue": 50000},
                "currentBalances": {"liquidationValue": 51000, "availableFunds": 1000}}
        })))
        .mount(&server)
        .await;
    let failing = Mock::given(path("/trader/v1/accounts/hash/transactions"))
        .respond_with(ResponseTemplate::new(500))
        .mount_as_scoped(&server)
        .await;
    let since = Some(jiff::Timestamp::now() - jiff::SignedDuration::from_hours(1));
    let options = || ReconciliationOptions {
        since,
        ..Default::default()
    };
    client
        .reconcile_account_with_options("hash", 1, options())
        .await
        .unwrap();
    let order = limit_order();
    assert!(matches!(
        risk.reserve("hash", "unread", &order).await,
        Err(Error::BaselineStale { reason, .. }) if reason.contains("cash transfers")
    ));
    drop(failing);

    Mock::given(path("/trader/v1/accounts/hash/transactions"))
        .and(query_param("types", "ACH_RECEIPT"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"type": "ACH_RECEIPT", "netAmount": 10000.0}
        ])))
        .mount(&server)
        .await;
    Mock::given(path("/trader/v1/accounts/hash/transactions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    client
        .reconcile_account_with_options("hash", 2, options())
        .await
        .unwrap();
    assert!(matches!(
        risk.reserve("hash", "read", &order).await,
        Err(Error::Halted(reason)) if reason.contains("Daily loss 9000")
    ));
}

/// A replacement reads the order it replaces first, so the risk check judges
/// an order placed elsewhere and not reconciled yet by its real payload, and
/// a replacement of an order Schwab no longer has is refused unsent.
#[tokio::test]
async fn replacing_an_unreconciled_order_reads_it_before_the_risk_check() {
    use rustyschwab::risk::{PortfolioLimits, PortfolioRisk};
    use std::collections::HashMap;
    use std::sync::Arc;
    let server = MockServer::start().await;
    let (base, _dir, _) = common::mock_client_with(&server, false, |config| {
        config.client.clock = common::stopped_clock()
    });
    let db = base.order_journal().database().clone();
    db.invalidate_account("hash", 1).await.unwrap();
    db.reconcile_snapshot(
        "hash",
        1,
        common::now_ms(&db),
        serde_json::json!({"securitiesAccount":{"currentBalances":{"availableFunds":"1000"},"positions":[]}}),
        vec![],
    )
    .await
    .unwrap();
    let limits = PortfolioLimits {
        max_open_quantity: 10.into(),
        max_open_notional: 1000.into(),
        max_position_quantity: 10.into(),
        max_snapshot_age_ms: common::DEFAULT_SNAPSHOT_AGE_MS,
        max_daily_loss: None,
        option_multipliers: Default::default(),
    };
    let client = base
        .with_risk_provider(Arc::new(PortfolioRisk::new(
            db,
            HashMap::from([("hash".into(), limits)]),
        )))
        .unwrap();
    // What Schwab calls AAPL, which the provider reads before the buy.
    Mock::given(method("GET"))
        .and(path("/marketdata/v1/quotes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "AAPL": {"symbol": "AAPL", "assetMainType": "EQUITY", "assetSubType": "COE"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/trader/v1/accounts/hash/orders/77"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "orderId": 77, "status": "WORKING", "orderStrategyType": "SINGLE",
            "orderType": "LIMIT", "price": 10.0, "quantity": 1.0,
            "filledQuantity": 0.0, "remainingQuantity": 1.0,
            "orderLegCollection": [{"orderLegType": "EQUITY", "legId": 1,
                "instruction": "BUY", "quantity": 1.0,
                "instrument": {"assetType": "EQUITY", "symbol": "AAPL"}}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/trader/v1/accounts/hash/orders/77"))
        .respond_with(ResponseTemplate::new(201).insert_header(
            "Location",
            "https://api.schwabapi.com/trader/v1/accounts/hash/orders/78",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let replaced = client
        .replace_order("hash", "77", &limit_order())
        .await
        .unwrap();
    assert_eq!(replaced.order_id.as_deref(), Some("78"));

    Mock::given(method("GET"))
        .and(path("/trader/v1/accounts/hash/orders/99"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    assert!(
        client
            .replace_order("hash", "99", &limit_order())
            .await
            .is_err()
    );
    // The refusal leaves no trace: no placeholder for reconciliation to
    // chase, and the account still admits orders.
    use rustyschwab::execution::ExecutionStore;
    assert!(
        !client
            .order_journal()
            .reconciliation_targets("hash")
            .await
            .unwrap()
            .contains(&"99".to_string())
    );
    Mock::given(method("POST"))
        .and(path("/trader/v1/accounts/hash/orders"))
        .respond_with(ResponseTemplate::new(201).insert_header(
            "Location",
            "https://api.schwabapi.com/trader/v1/accounts/hash/orders/79",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut other = limit_order();
    other.tag = Some("after-refusal".into());
    client.place_order("hash", &other).await.unwrap();
    server.verify().await;
}

/// A cancel only reduces risk: read traffic that tripped the breaker does
/// not refuse it, and it is sent once (a retried cancel that already landed
/// would answer 4xx and hide it).
#[tokio::test]
async fn a_cancel_is_sent_through_an_open_breaker_and_never_retried() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/trader/v1/accounts/hash/orders/42"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let (client, _dir, _) = common::mock_client_with(&server, false, |config| {
        config.client.circuit_breaker.failure_threshold = 1;
        config.client.retry.max_retries = 0;
    });
    assert!(client.get_account_numbers().await.is_err());
    assert_eq!(client.circuit_state(), CircuitState::Open);
    assert!(matches!(
        client.get_account_numbers().await,
        Err(Error::CircuitOpen)
    ));
    let error = client.cancel_order("hash", "42").await.unwrap_err();
    assert!(!matches!(error, Error::CircuitOpen), "{error:?}");
    server.verify().await;
}

#[tokio::test]
async fn working_orders_bypasses_open_breaker_unions_targets_and_skips_cancelable_children() {
    use rustyschwab::broker::TradingBackend;
    use serde_json::json;
    let server = MockServer::start().await;
    // Trip the circuit breaker using a failing read endpoint.
    Mock::given(method("GET"))
        .and(path("/trader/v1/accounts/accountNumbers"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/trader/v1/accounts/hash/orders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "orderId": 100, "status": "WORKING", "cancelable": true,
                "childOrderStrategies": [
                    {"orderId": 101, "status": "WORKING", "cancelable": true}
                ]
            },
            {
                "orderId": 200, "status": "FILLED", "cancelable": false,
                "childOrderStrategies": [
                    {"orderId": 201, "status": "WORKING", "cancelable": true}
                ]
            }
        ])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/trader/v1/accounts/hash/orders/999"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "orderId": 999, "status": "WORKING", "cancelable": true
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (client, _dir, _) = common::mock_client_with(&server, false, |config| {
        config.client.circuit_breaker.failure_threshold = 1;
        config.client.retry.max_retries = 0;
    });
    client
        .execution_store()
        .track_order("hash", "999")
        .await
        .unwrap();
    assert!(client.get_account_numbers().await.is_err());
    assert_eq!(client.circuit_state(), CircuitState::Open);
    let mut ids = client.working_orders("hash").await.unwrap();
    ids.sort();
    // 100 collected without descending into 101; 200 terminal so descended to 201; 999 unioned from targets.
    assert_eq!(ids, vec!["100", "201", "999"]);
    server.verify().await;
}

#[tokio::test]
async fn submission_408_and_unexpected_status_are_unknown_and_half_open_probe_records_post_transition_gen()
 {
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    for status in [408u16, 409u16, 502u16] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/trader/v1/accounts/hash/orders"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        let (client, _dir, _) = common::mock_client_with(&server, false, |config| {
            config.client.retry.max_retries = 0;
        });
        let err = client
            .place_order("hash", &limit_order())
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::SubmissionUnknown { .. }),
            "HTTP {status} must be SubmissionUnknown, got {err:?}"
        );
        server.verify().await;
    }

    // Half-open probe timeout records against post-transition generation and re-opens breaker.
    let server = MockServer::start().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cb = hits.clone();
    Mock::given(method("GET"))
        .and(path("/trader/v1/accounts/accountNumbers"))
        .respond_with(move |_: &wiremock::Request| {
            if hits_cb.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(200)
                    .set_body_json(json!([]))
                    .set_delay(Duration::from_millis(250))
            }
        })
        .mount(&server)
        .await;
    let (client, _dir, _) = common::mock_client_with(&server, false, |config| {
        config.client.circuit_breaker.failure_threshold = 1;
        config.client.circuit_breaker.open_duration = Duration::from_millis(30);
        config.client.timeout = Duration::from_millis(100);
        config.client.retry.max_retries = 0;
    });
    assert!(client.get_account_numbers().await.is_err());
    assert_eq!(client.circuit_state(), CircuitState::Open);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(client.circuit_state(), CircuitState::HalfOpen);
    let err = client.get_account_numbers().await.unwrap_err();
    assert!(
        matches!(err, Error::Timeout { .. } | Error::Network(_)),
        "expected Timeout/Network on slow half-open probe, got {err:?}"
    );
    assert_eq!(
        client.circuit_state(),
        CircuitState::Open,
        "timed-out HalfOpen probe must re-open the breaker"
    );
}
