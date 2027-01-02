use rustyschwab::{
    Error, SchwabClient, SchwabConfig,
    auth::{FileTokenStore, TokenSet, TokenStore, TokenStoreKind},
    clock::{Clock, ManualClock},
    coordination::Coordinator,
    execution::{ExecutionStore, SubmissionOutcome},
    remote::RemoteBackend,
    risk::{PortfolioLimits, PortfolioRisk, RiskProvider},
    types::trading::OrderRequest,
};
use rustyschwab_mcp::authority::{Authority, IdentityVerifier, ServiceIdentity, router};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, query_param},
};
struct TestIdentity;
#[async_trait::async_trait]
impl IdentityVerifier for TestIdentity {
    async fn verify(&self, token: &str) -> anyhow::Result<ServiceIdentity> {
        let subject = if token == "b".repeat(32) {
            "backend"
        } else if token == "o".repeat(32) {
            "operator"
        } else if token == "t".repeat(32) {
            "trader"
        } else if token == "m".repeat(32) {
            "market-feed"
        } else if token == "c".repeat(32) {
            "calendar-feed"
        } else {
            anyhow::bail!("invalid synthetic credential")
        };
        Ok(ServiceIdentity {
            subject: subject.into(),
            expires_at: jiff::Timestamp::now().as_second() as u64 + 120,
        })
    }
}
struct Setup {
    _dir: tempfile::TempDir,
    broker: MockServer,
    client: Arc<SchwabClient>,
    /// The client's clock, stopped at setup.
    clock: Arc<ManualClock>,
    url: String,
    policy: std::path::PathBuf,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Setup {
    fn drop(&mut self) {
        self.task.abort();
    }
}
fn grants() -> Value {
    json!([
        {"subject": "backend", "role": "backend"},
        {"subject": "operator", "role": "operator"},
        {
            "subject": "trader",
            "role": "trader",
            "policy": {
                "name": "desk",
                "identity_subject": "trader",
                "tools": ["place_order", "replace_order", "cancel_order"],
                "accounts": ["A"],
                "max_quantity": "2",
                "max_notional": "100",
                "price_collar_bps": 2000,
                "require_approval": true,
            },
        }
    ])
}
/// The baseline age a risk policy trusts when it leaves `max_snapshot_age_ms`
/// out. The client's state is on a clock stopped at setup, so a runner that
/// stalls between setup and an order does not age the baseline;
/// `gateway_refuses_an_order_on_a_stale_baseline` dates its baseline a
/// millisecond past this limit.
const MAX_SNAPSHOT_AGE_MS: i64 = 5_000;
async fn setup() -> Setup {
    setup_with_baseline_age(0).await
}
/// `setup`, with account A's baseline reconciled `age_ms` milliseconds
/// before the client's clock reads.
async fn setup_with_baseline_age(age_ms: i64) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let broker = MockServer::start().await;
    let clock = Arc::new(ManualClock::new(jiff::Timestamp::now()));
    let baseline_at = clock.now().as_millisecond() - age_ms;
    let mut config = SchwabConfig::default();
    config.client.clock = clock.clone();
    config.oauth.app_key = "k".repeat(32);
    config.oauth.app_secret = "s".repeat(16);
    config.oauth.tokens_file = dir.path().join("tokens.json");
    config.oauth.token_store_kind = TokenStoreKind::File;
    config.oauth.auto_refresh = false;
    config.oauth.capture_callback = false;
    config.client.base_url = broker.uri();
    config.client.rate_limit.enabled = false;
    config.streaming = None;
    FileTokenStore::new(config.oauth.tokens_file.clone())
        .save(&TokenSet::new(
            "synthetic".into(),
            "synthetic".into(),
            "".into(),
            "Bearer".into(),
            1800,
            "".into(),
            jiff::Timestamp::now(),
        ))
        .unwrap();
    let client = SchwabClient::new(config).unwrap();
    let db = client.order_journal().database().clone();
    db.reconcile_snapshot(
        "A",
        0,
        baseline_at,
        json!({"securitiesAccount":{"positions":[],"currentBalances":{"availableFunds":1000}}}),
        vec![],
    )
    .await
    .unwrap();
    let risk = Arc::new(PortfolioRisk::new(
        db,
        HashMap::from([(
            "A".into(),
            PortfolioLimits {
                max_open_quantity: 2.into(),
                max_open_notional: 100.into(),
                max_position_quantity: 10.into(),
                max_snapshot_age_ms: MAX_SNAPSHOT_AGE_MS,
                max_daily_loss: None,
                option_multipliers: Default::default(),
            },
        )]),
    ));
    let client = Arc::new(client.with_risk_provider(risk.clone()).unwrap());
    // The market every trader's price collar judges an AAPL limit against.
    Mock::given(method("GET"))
        .and(path("/marketdata/v1/AAPL/quotes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "AAPL": {
                "symbol": "AAPL",
                "quote": {
                    "bidPrice": 9.9,
                    "askPrice": 10.0,
                    "quoteTime": clock.now().as_millisecond()
                }
            }
        })))
        .mount(&broker)
        .await;
    // What Schwab calls AAPL, which the risk provider reads before a buy.
    Mock::given(method("GET"))
        .and(path("/marketdata/v1/quotes"))
        .and(query_param("symbols", "AAPL"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "AAPL": {"symbol": "AAPL", "assetMainType": "EQUITY", "assetSubType": "COE"}
        })))
        .mount(&broker)
        .await;
    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, grants().to_string()).unwrap();
    let state = Arc::new(Authority::new(
        client.clone(),
        risk,
        Arc::new(TestIdentity),
        policy.clone(),
        vec!["A".into()],
    ));
    state.validate().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    Setup {
        _dir: dir,
        broker,
        client,
        clock,
        url,
        policy,
        task,
    }
}
async fn post(setup: &Setup, route: &str, token: char, body: Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{}{route}", setup.url))
        .bearer_auth(token.to_string().repeat(32))
        .json(&body)
        .send()
        .await
        .unwrap()
}
fn order(tag: &str) -> Value {
    json!({"tag":tag,"orderStrategyType":"SINGLE","orderType":"LIMIT","session":"NORMAL","duration":"DAY","price":"10","orderLegCollection":[{"quantity":1,"instruction":"BUY","instrument":{"symbol":"AAPL","assetType":"EQUITY"}}]})
}
async fn approve(s: &Setup, order: &Value) {
    let digest = rustyschwab_mcp::policy::intent_digest(
        "place_order",
        &json!({"account_hash":"A","order":order}),
    );
    let expires_at = s.client.client_config().clock.now().as_second() + 60;
    assert_eq!(
        post(
            s,
            "/v1/operator",
            'o',
            json!({"action":"approve","principal":"desk","digest":digest,"expires_at":expires_at})
        )
        .await
        .status(),
        200
    );
}
/// A caller without a valid token cannot hold the general lane: before its
/// body arrives it is refused, so sixteen connections that send headers and
/// then stall leave every slot to the traders, and the probes keep a lane of
/// their own.
#[tokio::test]
async fn unauthenticated_slow_bodies_do_not_hold_the_traders_lane() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let s = setup().await;
    let address = s.url.trim_start_matches("http://").to_owned();
    let mut stalled = Vec::new();
    for _ in 0..16 {
        let mut stream = tokio::net::TcpStream::connect(&address).await.unwrap();
        let head = format!(
            "POST /v1/orders HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {}\r\n\
             Content-Type: application/json\r\nContent-Length: 4096\r\n\r\n",
            "x".repeat(32)
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stalled.push(stream);
    }
    for stream in &mut stalled {
        let mut reply = [0u8; 12];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut reply))
            .await
            .expect("refused before its body arrives")
            .unwrap();
        assert_eq!(
            &reply,
            b"HTTP/1.1 401",
            "{}",
            String::from_utf8_lossy(&reply)
        );
    }
    let lease = post(&s, "/v1/lease", 't', json!({"action":"acquire"})).await;
    assert_eq!(lease.status(), 200, "a trader still gets a slot");
    let live = reqwest::get(format!("{}/livez", s.url)).await.unwrap();
    assert_eq!(live.status(), 200);
    drop(stalled);
}

#[tokio::test]
async fn two_remote_clients_share_intents_quotas_and_fencing() {
    let s = setup().await;
    let a = RemoteBackend::new(&format!("{}/v1/backend", s.url), "b".repeat(32).into()).unwrap();
    let b = a.clone();
    let id = a
        .begin_once("shared", "place_order", json!({"tag":"one"}), None)
        .await
        .unwrap();
    // Typed trading-control errors survive the wire; the worker sees the
    // same variant a local journal would return.
    assert!(matches!(
        b.begin_once("shared", "place_order", json!({"tag":"two"}), None)
            .await,
        Err(rustyschwab::Error::ReconciliationRequired { attempt_id }) if attempt_id == id
    ));
    let envelope = post(
        &s,
        "/v1/backend",
        'b',
        json!({"operation":"begin","arguments":{"account":"shared","operation":"place_order","request":{"tag":"two"},"dedup_key":null}}),
    )
    .await;
    assert_eq!(envelope.status(), 409);
    let envelope: Value = envelope.json().await.unwrap();
    assert_eq!(envelope["kind"], "reconciliation_required", "{envelope}");
    assert_eq!(envelope["attempt_id"], id, "{envelope}");
    a.finish(&id, SubmissionOutcome::Rejected).await.unwrap();
    // The same resolution again is no conflict; a different one is.
    a.finish(&id, SubmissionOutcome::Rejected).await.unwrap();
    assert!(matches!(
        a.finish(&id, SubmissionOutcome::Accepted { order_id: None })
            .await,
        Err(rustyschwab::Error::Duplicate(_))
    ));
    let second = b
        .begin_once("shared", "place_order", json!({"tag":"two"}), None)
        .await
        .unwrap();
    b.finish(&second, SubmissionOutcome::Rejected)
        .await
        .unwrap();
    // A rejection releases its tag; an acceptance consumes it for every client.
    let retried = a
        .begin_once("shared", "place_order", json!({"tag":"one"}), None)
        .await
        .unwrap();
    a.finish(
        &retried,
        SubmissionOutcome::Accepted {
            order_id: Some("1".into()),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        b.begin_once("shared", "place_order", json!({"tag":"one"}), None)
            .await,
        Err(rustyschwab::Error::Duplicate(_))
    ));
    assert!(a.quota("shared-quota", 1, 1).await.unwrap().is_zero());
    assert!(!b.quota("shared-quota", 1, 1).await.unwrap().is_zero());
    let old = a
        .acquire("shared-owner", "worker-a", Duration::from_secs(30))
        .await
        .unwrap();
    Coordinator::release(&a, &old).await.unwrap();
    let new = b
        .acquire("shared-owner", "worker-b", Duration::from_secs(30))
        .await
        .unwrap();
    assert!(new.epoch > old.epoch);
    assert!(!a.valid(&old).await.unwrap());
    assert!(b.valid(&new).await.unwrap());
    a.set_operator_halt(Some("review".into()), "spoofed-name")
        .await
        .unwrap();
    assert!(b.operator_halt().await.unwrap().is_some());
    // Protocol refusals stay opaque and never masquerade as a broker reply.
    let refused = b.set_operator_halt(None, "backend").await.unwrap_err();
    assert!(
        matches!(
            &refused,
            rustyschwab::Error::Remote { status, .. } if *status == reqwest::StatusCode::FORBIDDEN
        ),
        "Only the verified operator endpoint may clear a remote halt: {refused:?}"
    );
    assert_eq!(refused.http_status(), None);
    assert!(!refused.is_retryable());
    s.client.resume_submissions();
    assert!(b.operator_halt().await.unwrap().is_some());
    let audit = a.audit_page(0, 100).await.unwrap();
    assert!(
        audit
            .iter()
            .any(|e| e.kind == "operator_halt_changed" && e.subject == "backend")
    );
    assert_eq!(
        post(&s, "/v1/backend", 't', json!({"operation":"health"}))
            .await
            .status(),
        403
    );
}
#[tokio::test]
async fn verified_approval_gateway_fencing_replay_and_operator_revocation() {
    let s = setup().await;
    Mock::given(method("POST"))
        .and(path("/trader/v1/accounts/A/orders"))
        .respond_with(ResponseTemplate::new(201).insert_header(
            "Location",
            "https://api.schwabapi.com/trader/v1/accounts/A/orders/7",
        ))
        .expect(1)
        .mount(&s.broker)
        .await;
    let first = order("gateway-one");
    let typed: rustyschwab::types::trading::OrderRequest =
        serde_json::from_value(first.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(&typed).unwrap(),
        first,
        "gateway approval normalization changed input"
    );
    assert_eq!(post(&s,"/v1/operator",'t',json!({"action":"approve","principal":"desk","digest":"a".repeat(64),"expires_at":jiff::Timestamp::now().as_second()+60})).await.status(),403);
    assert_eq!(
        post(
            &s,
            "/v1/operator",
            'b',
            json!({"action":"halt","reason":"spoof"})
        )
        .await
        .status(),
        403
    );
    approve(&s, &first).await;
    let digest = rustyschwab_mcp::policy::intent_digest(
        "place_order",
        &json!({"account_hash":"A","order":first}),
    );
    let audit = rustyschwab::execution::OrderJournal::new(
        s.client
            .auth_manager()
            .config()
            .tokens_file
            .with_extension("orders.json")
            .with_extension(format!(
                "{}.audit.json",
                rustyschwab_mcp::policy::digest(b"desk")
            )),
    );
    assert!(audit.is_approved("desk", &digest).await.unwrap());
    assert_eq!(
        audit.approval_operator(&digest).await.unwrap(),
        Some("operator".into())
    );
    let mut policy: rustyschwab_mcp::policy::PrincipalPolicy =
        serde_json::from_value(grants()[2]["policy"].clone()).unwrap();
    policy.approved_intents.insert(digest);
    policy
        .authorize("place_order", &json!({"account_hash":"A","order":first}))
        .unwrap();
    let lease: Value = post(&s, "/v1/lease", 't', json!({"action":"acquire"}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(lease["owner"], "trader", "{lease}");
    let request = json!({"request_id":uuid::Uuid::new_v4().to_string(),"account_hash":"A","action":{"kind":"place","order":first},"lease":lease});
    let response = post(&s, "/v1/orders", 't', request.clone()).await;
    assert_eq!(response.status(), 200);
    let result: Value = response.json().await.unwrap();
    assert_eq!(result["status"], "accepted", "{result}");
    assert_eq!(post(&s, "/v1/orders", 't', request).await.status(), 403);
    assert_eq!(
        post(
            &s,
            "/v1/lease",
            't',
            json!({"action":"release","lease":lease})
        )
        .await
        .status(),
        200
    );
    let second = order("gateway-two");
    approve(&s, &second).await;
    let stale = json!({"request_id":uuid::Uuid::new_v4().to_string(),"account_hash":"A","action":{"kind":"place","order":second},"lease":lease});
    let refused = post(&s, "/v1/orders", 't', stale).await;
    assert_eq!(refused.status(), 409);
    let refused: Value = refused.json().await.unwrap();
    assert_eq!(refused["kind"], "ownership_lost", "{refused}");
    let new_lease: Value = post(&s, "/v1/lease", 't', json!({"action":"acquire"}))
        .await
        .json()
        .await
        .unwrap();
    let mut policy = grants();
    policy
        .as_array_mut()
        .unwrap()
        .retain(|g| g["role"] != "operator");
    std::fs::write(&s.policy, policy.to_string()).unwrap();
    let revoked = json!({"request_id":uuid::Uuid::new_v4().to_string(),"account_hash":"A","action":{"kind":"place","order":second},"lease":new_lease});
    assert_eq!(post(&s, "/v1/orders", 't', revoked).await.status(), 403);
    s.broker.verify().await;
}

#[tokio::test]
async fn gateway_reports_broker_rejections_with_a_typed_envelope() {
    let s = setup().await;
    Mock::given(method("POST"))
        .and(path("/trader/v1/accounts/A/orders"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "errors":[{
                "id":"e1",
                "status":"400",
                "title":"Bad Request",
                "detail":"Symbol not tradable"
            }]
        })))
        .expect(1)
        .mount(&s.broker)
        .await;
    let order = order("gateway-rejected");
    approve(&s, &order).await;
    let lease: Value = post(&s, "/v1/lease", 't', json!({"action":"acquire"}))
        .await
        .json()
        .await
        .unwrap();
    let request = json!({"request_id":uuid::Uuid::new_v4().to_string(),"account_hash":"A","action":{"kind":"place","order":order},"lease":lease});
    let response = post(&s, "/v1/orders", 't', request).await;
    assert_eq!(response.status(), 200);
    let result: Value = response.json().await.unwrap();
    assert_eq!(result["status"], "rejected", "{result}");
    assert_eq!(result["error"]["kind"], "broker", "{result}");
    assert_eq!(result["error"]["status"], 400, "{result}");
    assert!(
        result["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.contains("Symbol not tradable")),
        "broker detail must not cross the gateway: {result}"
    );
    s.broker.verify().await;
}

/// The gateway won't trade on a baseline older than the policy allows: the
/// order is refused with a typed envelope and never reaches the broker. The
/// baseline is a millisecond past the limit by the client's stopped clock,
/// so the refusal doesn't depend on how fast the runner is.
#[tokio::test]
async fn gateway_refuses_an_order_on_a_stale_baseline() {
    let s = setup_with_baseline_age(MAX_SNAPSHOT_AGE_MS + 1).await;
    Mock::given(method("POST"))
        .and(path("/trader/v1/accounts/A/orders"))
        .respond_with(ResponseTemplate::new(201))
        .expect(0)
        .mount(&s.broker)
        .await;
    let order = order("gateway-stale");
    approve(&s, &order).await;
    let lease: Value = post(&s, "/v1/lease", 't', json!({"action":"acquire"}))
        .await
        .json()
        .await
        .unwrap();
    let request = json!({"request_id":uuid::Uuid::new_v4().to_string(),"account_hash":"A","action":{"kind":"place","order":order},"lease":lease});
    let response = post(&s, "/v1/orders", 't', request).await;
    assert_eq!(response.status(), 200);
    let result: Value = response.json().await.unwrap();
    assert_eq!(result["status"], "rejected", "{result}");
    assert_eq!(result["error"]["kind"], "baseline_stale", "{result}");
    assert_eq!(result["error"]["account"], "A", "{result}");
    s.broker.verify().await;
}

/// An operator's list of intents awaiting approval covers the hours asked
/// for by the client's clock, at most thirty days: one last asked for
/// exactly that long ago is listed, one a millisecond older is not.
#[tokio::test]
async fn pending_intents_cover_exactly_the_hours_asked_by_the_clients_clock() {
    use rustyschwab::broker::TradingBackend;
    use rustyschwab::execution::OrderJournal;
    let s = setup().await;
    let asked_at = s.clock.now();
    let journal = OrderJournal::with_clock(
        s.client
            .principal_journal_path(&rustyschwab_mcp::policy::digest(b"desk")),
        s.clock.clone(),
    );
    let args = json!({"account_hash": "A", "order": order("pending")});
    let digest = rustyschwab_mcp::policy::intent_digest("place_order", &args);
    journal
        .record_intent("desk", &digest, "place_order", &args)
        .await
        .unwrap();
    const THIRTY_DAYS_MS: i64 = 30 * 24 * 3_600_000;
    for (hours, after_ms, listed) in [
        (1, 3_600_000, true),
        (1, 3_600_001, false),
        (100_000, THIRTY_DAYS_MS, true),
        (100_000, THIRTY_DAYS_MS + 1, false),
    ] {
        s.clock
            .set(asked_at + jiff::SignedDuration::from_millis(after_ms));
        let pending: Value = post(
            &s,
            "/v1/operator",
            'o',
            json!({"action": "pending", "principal": "desk", "hours": hours}),
        )
        .await
        .json()
        .await
        .unwrap();
        let digests: Vec<&str> = pending["intents"]
            .as_array()
            .unwrap_or_else(|| panic!("{pending}"))
            .iter()
            .filter_map(|i| i["digest"].as_str())
            .collect();
        assert_eq!(digests.contains(&digest.as_str()), listed, "{after_ms} ms");
    }
}

#[tokio::test]
async fn paper_gateway_uses_verified_approvals_and_isolates_market_ingestion() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    async fn call(app: &axum::Router, route: &str, token: &str, body: Value) -> (u16, Value) {
        let reply = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(route)
                    .header("host", "127.0.0.1")
                    .header("authorization", format!("Bearer {}", token.repeat(32)))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = reply.status().as_u16();
        let bytes = to_bytes(reply.into_body(), 8 * 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    let dir = tempfile::tempdir().unwrap();
    let config = serde_json::from_str(include_str!("../../../ops/paper/config.json")).unwrap();
    let paper = Arc::new(
        rustyschwab::paper::PaperBroker::open(dir.path().join("state/paper.sqlite3"), config)
            .await
            .unwrap(),
    );
    let policy = dir.path().join("policy.json");
    let mut roles = grants();
    roles[2]["policy"]["accounts"] = json!(["paper-demo", "ghost"]);
    std::fs::write(&policy, roles.to_string()).unwrap();
    let app = router(Arc::new(Authority::new_paper(
        paper.clone(),
        Arc::new(TestIdentity),
        policy.clone(),
    )));
    let session =
        json!({"sequence":1,"at_ms":0,"kind":{"kind":"session","session_id":"test","open":true}});
    assert_eq!(
        call(&app, "/v1/paper/events", "t", session.clone()).await.0,
        403
    );
    // Operator authority no longer implicitly authorizes synthetic market input.
    assert_eq!(
        call(&app, "/v1/paper/events", "o", session.clone()).await.0,
        403
    );
    roles.as_array_mut().unwrap().extend([
        json!({"subject":"calendar-feed","role":"paper_calendar"}),
        json!({"subject":"market-feed","role":"paper_market_data"}),
    ]);
    std::fs::write(&policy, roles.to_string()).unwrap();
    assert_eq!(
        call(&app, "/v1/paper/events", "m", session.clone()).await.0,
        403
    );
    assert_eq!(call(&app, "/v1/paper/events", "c", session).await.0, 200);
    let fault = json!({"sequence":2,"at_ms":100,"kind":{"kind":"fault","fault":"reject_next"}});
    assert_eq!(
        call(&app, "/v1/paper/events", "m", fault.clone()).await.0,
        403
    );
    assert_eq!(call(&app, "/v1/paper/events", "o", fault).await.0, 403);
    let audit = paper.order_journal().audit_page(0, 100).await.unwrap();
    let event = audit
        .iter()
        .find(|entry| entry.kind == "paper_event")
        .unwrap();
    assert_eq!(event.payload["provenance"]["source"], "authority");
    assert_eq!(event.payload["provenance"]["subject"], "calendar-feed");
    assert_eq!(call(&app,"/v1/paper/events","m",json!({"sequence":2,"at_ms":100,"kind":{"kind":"quote","symbol":"ABC","source_at_ms":100,"bid":"10","ask":"10.01","bid_size":"10","ask_size":"10"}})).await.0,200);
    let (_, lease) = call(&app, "/v1/lease", "t", json!({"action":"acquire"})).await;
    let request:rustyschwab::types::trading::OrderRequest=serde_json::from_value(json!({"tag":"paper-approved","orderStrategyType":"SINGLE","orderType":"LIMIT","session":"NORMAL","duration":"DAY","price":"11","orderLegCollection":[{"quantity":"1","instruction":"BUY","instrument":{"symbol":"ABC","assetType":"EQUITY"}}]})).unwrap();
    let args = json!({"account_hash":"paper-demo","order":request});
    let digest = rustyschwab_mcp::policy::intent_digest("place_order", &args);
    let gateway = json!({"request_id":uuid::Uuid::new_v4().to_string(),"account_hash":"paper-demo","lease":lease,"action":{"kind":"place","order":request}});
    assert_eq!(call(&app, "/v1/orders", "t", gateway.clone()).await.0, 403);
    assert_eq!(call(&app,"/v1/operator","o",json!({"action":"approve","principal":"desk","digest":digest,"expires_at":jiff::Timestamp::now().as_second()+60})).await.0,200);
    let (status, accepted) = call(&app, "/v1/orders", "t", gateway.clone()).await;
    assert_eq!(status, 200, "{accepted}");
    assert_eq!(accepted["status"], "accepted");
    assert_eq!(accepted["mode"], "paper");
    assert_ne!(call(&app, "/v1/orders", "t", gateway).await.0, 200);
    assert_eq!(
        call(&app, "/v1/paper/account", "t", json!({"account":"other"}))
            .await
            .0,
        403
    );
    // Granted by policy but unknown to the venue: the venue's 404 crosses the
    // gateway as the venue shaped it, not as an authority failure.
    let (status, missing) = call(&app, "/v1/paper/account", "t", json!({"account":"ghost"})).await;
    assert_eq!(status, 404, "{missing}");
    assert_eq!(missing["kind"], "broker");
    assert_eq!(missing["status"], 404);
    let (_, report) = call(
        &app,
        "/v1/paper/account",
        "t",
        json!({"account":"paper-demo"}),
    )
    .await;
    assert_eq!(report["snapshot"]["ledger"]["cash"], "100000");
    assert_eq!(report["orders"].as_array().unwrap().len(), 1);
    let (_,result)=call(&app,"/v1/paper/events","m",json!({"sequence":3,"at_ms":200,"kind":{"kind":"quote","symbol":"ABC","source_at_ms":200,"bid":"10","ask":"10.01","bid_size":"1","ask_size":"1"}})).await;
    assert_eq!(result["fills"].as_array().unwrap().len(), 1);
    assert_eq!(
        paper.get_order("paper-demo", "1").await.unwrap().status,
        rustyschwab::paper::PaperOrderStatus::Filled
    );
}

/// The principal's guardrails hold at the gateway as on the MCP path: a
/// limit priced through the collar is refused before any approval is
/// spent, and the day's order budget refuses the next submission once the
/// audit record opens, giving its approval back.
#[tokio::test]
async fn gateway_enforces_the_price_collar_and_the_daily_budget() {
    let s = setup().await;
    let mut roles = grants();
    roles[2]["policy"]["price_collar_bps"] = json!(100);
    roles[2]["policy"]["max_daily_orders"] = json!(1);
    std::fs::write(&s.policy, roles.to_string()).unwrap();
    Mock::given(method("POST"))
        .and(path("/trader/v1/accounts/A/orders"))
        .respond_with(ResponseTemplate::new(201).insert_header(
            "Location",
            "https://api.schwabapi.com/trader/v1/accounts/A/orders/7",
        ))
        .expect(1)
        .mount(&s.broker)
        .await;
    let lease: Value = post(&s, "/v1/lease", 't', json!({"action":"acquire"}))
        .await
        .json()
        .await
        .unwrap();
    let submit = |order: &Value| {
        json!({"request_id":uuid::Uuid::new_v4().to_string(),"account_hash":"A",
               "action":{"kind":"place","order":order},"lease":lease})
    };

    // 10.20 is two percent through the 10.00 ask; the collar allows one.
    let mut through = order("gateway-through");
    through["price"] = json!("10.2");
    approve(&s, &through).await;
    let response = post(&s, "/v1/orders", 't', submit(&through)).await;
    assert_eq!(response.status(), 422);
    let refused: Value = response.json().await.unwrap();
    assert_eq!(refused["kind"], "risk_denied", "{refused}");
    assert!(
        refused["message"].as_str().unwrap().contains("bps through"),
        "{refused}"
    );

    let first = order("gateway-first");
    approve(&s, &first).await;
    let accepted: Value = post(&s, "/v1/orders", 't', submit(&first))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(accepted["status"], "accepted", "{accepted}");

    let second = order("gateway-second");
    approve(&s, &second).await;
    let over: Value = post(&s, "/v1/orders", 't', submit(&second))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(over["status"], "rejected", "{over}");
    assert_eq!(over["error"]["kind"], "risk_denied", "{over}");
    assert!(
        over["error"]["message"]
            .as_str()
            .unwrap()
            .contains("orders for the trading day"),
        "{over}"
    );
    s.broker.verify().await;
}

/// A worker's order reaches the authority's risk provider through the
/// backend route rather than through the client that owns the provider, so
/// the authority screens it with its own client: a buy of an ETF ordered as
/// `EQUITY` is refused by Schwab's word for it, at a reservation, a
/// replacement and a check alike, and a buy of common stock is reserved.
#[tokio::test]
async fn a_workers_buy_is_screened_by_the_authority() {
    let s = setup().await;
    Mock::given(method("GET"))
        .and(path("/marketdata/v1/quotes"))
        .and(query_param("symbols", "SPY"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "SPY": {"symbol": "SPY", "assetMainType": "EQUITY", "assetSubType": "ETF"}
        })))
        .mount(&s.broker)
        .await;
    let worker =
        RemoteBackend::new(&format!("{}/v1/backend", s.url), "b".repeat(32).into()).unwrap();
    let buy = |symbol: &str| -> OrderRequest {
        let mut order = order("worker");
        order["orderLegCollection"][0]["instrument"]["symbol"] = symbol.into();
        serde_json::from_value(order).unwrap()
    };
    let etfs = "Built-in portfolio risk covers long equity only; ETFs need a deployment's \
        own risk provider";
    for refused in [
        worker.reserve("A", "etf", &buy("SPY")).await,
        worker
            .reserve_replacement("A", "etf-replacement", &buy("SPY"), "123")
            .await,
        worker.check("A", &buy("SPY"), None).await,
    ] {
        assert!(
            matches!(&refused, Err(Error::RiskDenied(r)) if r == etfs),
            "{refused:?}"
        );
    }
    worker.check("A", &buy("AAPL"), None).await.unwrap();
    worker.reserve("A", "stock", &buy("AAPL")).await.unwrap();
}

#[tokio::test]
async fn admit_bounds_auth_checks_and_verifies_once_per_request() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingIdentity {
        calls: Arc<AtomicUsize>,
        gate: Arc<tokio::sync::Notify>,
        block_invalid: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl IdentityVerifier for CountingIdentity {
        async fn verify(&self, token: &str) -> anyhow::Result<ServiceIdentity> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if token == "z".repeat(32) && self.block_invalid.load(Ordering::SeqCst) {
                self.gate.notified().await;
                anyhow::bail!("blocked invalid token");
            }
            let subject = if token == "o".repeat(32) {
                "operator"
            } else if token == "t".repeat(32) {
                "trader"
            } else {
                anyhow::bail!("invalid")
            };
            Ok(ServiceIdentity {
                subject: subject.into(),
                expires_at: jiff::Timestamp::now().as_second() as u64 + 120,
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let config = serde_json::from_str(include_str!("../../../ops/paper/config.json")).unwrap();
    let paper = Arc::new(
        rustyschwab::paper::PaperBroker::open(dir.path().join("state/paper.sqlite3"), config)
            .await
            .unwrap(),
    );
    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, grants().to_string()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    let block_invalid = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let authority = Arc::new(Authority::new_paper(
        paper,
        Arc::new(CountingIdentity {
            calls: calls.clone(),
            gate: gate.clone(),
            block_invalid: block_invalid.clone(),
        }),
        policy,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, router(authority)).await.unwrap();
    });

    // A legitimate request verifies the bearer token exactly once.
    let status = reqwest::Client::new()
        .post(format!("{url}/v1/lease"))
        .bearer_auth("t".repeat(32))
        .json(&json!({"action": "acquire"}))
        .send()
        .await
        .unwrap();
    assert_eq!(status.status(), 200);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Fill all 32 auth_capacity permits with slow unauthenticated requests.
    let mut stalled = Vec::new();
    for _ in 0..32 {
        let url = url.clone();
        stalled.push(tokio::spawn(async move {
            reqwest::Client::new()
                .post(format!("{url}/v1/lease"))
                .bearer_auth("z".repeat(32))
                .json(&json!({"action": "acquire"}))
                .send()
                .await
                .unwrap()
                .status()
        }));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while calls.load(Ordering::SeqCst) < 33 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    // The 33rd unauthenticated request is shed with 503 BEFORE calling verify().
    let overflow = reqwest::Client::new()
        .post(format!("{url}/v1/lease"))
        .bearer_auth("x".repeat(32))
        .json(&json!({"action": "acquire"}))
        .send()
        .await
        .unwrap();
    assert_eq!(overflow.status(), 503);
    assert_eq!(calls.load(Ordering::SeqCst), 33);

    // Operator lane keeps its own auth semaphore and still succeeds.
    let op = reqwest::Client::new()
        .post(format!("{url}/v1/operator"))
        .bearer_auth("o".repeat(32))
        .json(&json!({"action": "status"}))
        .send()
        .await
        .unwrap();
    assert_eq!(op.status(), 200);

    block_invalid.store(false, Ordering::SeqCst);
    gate.notify_waiters();
    for task in stalled {
        let _ = task.await;
    }
    server.abort();
}
