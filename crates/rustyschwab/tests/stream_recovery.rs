use futures_util::{SinkExt, StreamExt};
use rustyschwab::{
    auth::{AuthManager, FileTokenStore, OAuthConfig, TokenSet, TokenStore, TokenStoreKind},
    config::{ChannelKind, StreamConfig},
    coordination::{Coordinator, Lease},
    streaming::{StreamClient, StreamerIdentity},
    types::streaming::{StreamEnd, StreamMessage, StreamService},
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, protocol::frame::coding::CloseCode},
};

fn client(url: String, capacity: usize) -> (StreamClient, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tokens.json");
    FileTokenStore::new(path.clone())
        .save(&TokenSet::new(
            "access".into(),
            "refresh".into(),
            "".into(),
            "Bearer".into(),
            1800,
            "".into(),
            jiff::Timestamp::now(),
        ))
        .unwrap();
    let auth = AuthManager::new(OAuthConfig {
        app_key: "k".repeat(32),
        app_secret: "s".repeat(16),
        tokens_file: path,
        token_store_kind: TokenStoreKind::File,
        auto_refresh: false,
        ..Default::default()
    })
    .unwrap();
    let mut config = StreamConfig {
        websocket_url: url,
        channel_kind: ChannelKind::Bounded(capacity),
        ..Default::default()
    };
    config.reconnect.initial_backoff = Duration::from_millis(10);
    config.reconnect.max_backoff = Duration::from_millis(20);
    config.reconnect.max_retries = Some(1);
    (
        StreamClient::new(config, auth, StreamerIdentity::new("customer", "correl")).unwrap(),
        dir,
    )
}
async fn request(ws: &mut WebSocketStream<TcpStream>) -> Value {
    let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
    serde_json::from_str(&text).unwrap()
}
fn ack(request: &Value, code: i32) -> Value {
    let r = &request["requests"][0];
    json!({"service":r["service"],"command":r["command"],"requestid":r["requestid"],"SchwabClientCorrelId":"correl","timestamp":1,"content":{"code":code,"msg":"synthetic"}})
}
async fn login(listener: &TcpListener) -> WebSocketStream<TcpStream> {
    let (tcp, _) = listener.accept().await.unwrap();
    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
    let req = request(&mut ws).await;
    ws.send(Message::Text(
        json!({"response":[ack(&req,0)]}).to_string().into(),
    ))
    .await
    .unwrap();
    ws
}

/// `disconnect` returns only once the closing handshake is done: the
/// streamer has the LOGOUT and then a normal-closure Close frame, and has
/// answered it. Before, `disconnect` gave the writer a fixed 150 ms and cut
/// the socket, so a busy machine lost the LOGOUT and no Close was ever sent.
#[tokio::test]
async fn disconnect_logs_out_and_closes_the_socket_before_it_returns() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let (received, mut frames) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        let mut seen = Vec::new();
        while let Some(Ok(frame)) = ws.next().await {
            let close = frame.is_close();
            seen.push(frame);
            if close {
                break;
            }
        }
        // Recorded before the next read, which sends the answering Close.
        received.send(seen).unwrap();
        while ws.next().await.is_some() {}
    });
    client.connect().await.unwrap();
    client.disconnect().await;
    let frames = frames
        .try_recv()
        .expect("disconnect returned before the streamer had its Close");
    let logout = frames
        .iter()
        .filter_map(|frame| frame.to_text().ok())
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .find(|request| request["requests"][0]["command"] == "LOGOUT");
    assert!(logout.is_some(), "no LOGOUT before the Close: {frames:?}");
    match frames.last() {
        Some(Message::Close(Some(close))) => assert_eq!(close.code, CloseCode::Normal),
        other => panic!("the last frame must be a normal Close: {other:?}"),
    }
    assert_eq!(client.status().ended, Some(StreamEnd::Disconnected));
    server.await.unwrap();
}

/// A streamer that never answers the Close can't hold `disconnect` up past
/// its bound, and the stream still ends as the caller asked.
#[tokio::test]
async fn disconnect_does_not_wait_on_a_streamer_that_never_answers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let server = tokio::spawn(async move {
        // Logged in, then never reads again, so the Close goes unanswered.
        let _ws = login(&listener).await;
        std::future::pending::<()>().await;
    });
    client.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), client.disconnect())
        .await
        .expect("disconnect must give up on a silent streamer");
    assert_eq!(client.status().ended, Some(StreamEnd::Disconnected));
    assert!(!client.is_authenticated());
    server.abort();
}

#[tokio::test]
async fn subscription_ack_is_processed_when_it_is_second_in_a_frame() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        let req = request(&mut ws).await;
        let mut unrelated = ack(&req, 0);
        unrelated["requestid"] = "unrelated".into();
        ws.send(Message::Text(
            json!({"response":[unrelated,ack(&req,0)]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });
    client.connect().await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(1),
        client.subscribe(StreamService::LeveloneEquities, vec!["AAPL".into()]),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        client.confirmed_subscriptions()["LEVELONE_EQUITIES"],
        vec!["AAPL"]
    );
    client.disconnect().await;
    server.await.unwrap();
}

#[tokio::test]
async fn rejected_subscription_is_not_committed_locally() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        let req = request(&mut ws).await;
        ws.send(Message::Text(
            json!({"response":[ack(&req,21)]}).to_string().into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });
    client.connect().await.unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            client.subscribe(StreamService::LeveloneEquities, vec!["AAPL".into()])
        )
        .await
        .unwrap()
        .is_err()
    );
    assert!(client.confirmed_subscriptions().is_empty());
    client.disconnect().await;
    server.await.unwrap();
}

#[tokio::test]
async fn queue_overflow_is_visible_to_a_slow_receiver() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 1);
    let (go, wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        wait.await.unwrap();
        for i in 0..8 {
            let frame = json!({"data":[{"service":"LEVELONE_EQUITIES","timestamp":i,"command":"SUBS","content":[{"key":"AAPL","1":i}]}]});
            if ws
                .send(Message::Text(frame.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    });
    client.connect().await.unwrap();
    go.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while client.status().lost_messages == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // Data is stale, but the session is not: requests still go out.
    assert!(!client.status().ready);
    assert!(client.is_authenticated());
    let mut rx = client.get_receiver().unwrap();
    match rx.recv().await.unwrap() {
        StreamMessage::State(state) => {
            assert!(state.lost_messages > 0);
            assert!(!state.ready);
        }
        other => panic!("Expected explicit loss notification, got {other:?}"),
    }
    client.disconnect().await;
    server.await.unwrap();
}

/// A coordinator with no state file: every lease is granted, renewed and
/// released at once, for tests of the stream's own deadlines that a disk
/// would otherwise add to.
#[derive(Debug)]
struct NoDisk;
#[async_trait::async_trait]
impl Coordinator for NoDisk {
    async fn quota(&self, _: &str, _: u32, _: u32) -> rustyschwab::Result<Duration> {
        Ok(Duration::ZERO)
    }
    async fn acquire(
        &self,
        resource: &str,
        owner: &str,
        ttl: Duration,
    ) -> rustyschwab::Result<Lease> {
        Ok(Lease {
            resource: resource.into(),
            owner: owner.into(),
            epoch: 1,
            expires_at: jiff::Timestamp::now().as_millisecond() + ttl.as_millis() as i64,
        })
    }
    async fn renew(&self, lease: &Lease, _: Duration) -> rustyschwab::Result<Lease> {
        Ok(lease.clone())
    }
    async fn release(&self, _: &Lease) -> rustyschwab::Result<()> {
        Ok(())
    }
    async fn valid(&self, _: &Lease) -> rustyschwab::Result<bool> {
        Ok(true)
    }
}

/// A login the streamer never answers is ended by the login's own deadline,
/// not by the longer one `connect()` keeps for a connection that hangs, and
/// the connection task stops.
#[tokio::test]
async fn silent_login_times_out_and_stops_connection_task() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    // The stream's lease is written to its state file, which on a slow disk
    // takes seconds: no disk here, so the login's deadline is all that counts.
    let client = client.with_coordinator(Arc::new(NoDisk)).unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let _ = request(&mut ws).await;
        // The socket stays open, and the login is never answered.
        std::future::pending::<()>().await;
    });
    let mut rx = client.get_receiver().unwrap();
    assert!(client.connect().await.is_err());
    // The end says which deadline fell: the login's ends the attempt with
    // "Login timeout", `connect()`'s with "connect() did not complete".
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Some(StreamMessage::State(status)) if status.ended.is_some() => {
                    return status.ended.unwrap();
                }
                Some(_) => continue,
                None => panic!("the end is reported before the receiver ends"),
            }
        }
    })
    .await
    .unwrap();
    match ended {
        StreamEnd::ConnectFailed { message } => {
            assert!(message.contains("Login timeout"), "{message}")
        }
        other => panic!("the login's deadline should end the attempt, not {other:?}"),
    }
    assert!(!client.is_running());
    assert!(!client.status().ready);
    server.abort();
}

#[tokio::test]
async fn reconnect_is_not_ready_until_subscription_replay_is_acknowledged() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let (replaying, replay) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        let req = request(&mut ws).await;
        ws.send(Message::Text(
            json!({"response":[ack(&req,0)]}).to_string().into(),
        ))
        .await
        .unwrap();
        // Abrupt close must recover; desired state only includes acknowledged subscriptions.
        drop(ws);
        let mut ws = login(&listener).await;
        let req = request(&mut ws).await;
        assert_eq!(req["requests"][0]["parameters"]["keys"], "AAPL");
        replaying.send(()).unwrap();
        wait.await.unwrap();
        ws.send(Message::Text(
            json!({"response":[ack(&req,0)]}).to_string().into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });
    client.connect().await.unwrap();
    client
        .subscribe(StreamService::LeveloneEquities, vec!["AAPL".into()])
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), replay)
        .await
        .unwrap()
        .unwrap();
    assert!(!client.status().ready);
    assert!(client.status().generation >= 2);
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !client.status().ready {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    client.disconnect().await;
    server.await.unwrap();
}

/// `view` re-fields a live subscription with Schwab's VIEW command.
#[tokio::test]
async fn view_changes_fields_of_live_subscriptions() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        let subscribe = request(&mut ws).await;
        ws.send(Message::Text(
            json!({"response":[ack(&subscribe,0)]}).to_string().into(),
        ))
        .await
        .unwrap();
        let view = request(&mut ws).await;
        ws.send(Message::Text(
            json!({"response":[ack(&view,29)]}).to_string().into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
        view
    });
    client.connect().await.unwrap();
    client
        .subscribe(StreamService::LeveloneEquities, vec!["AAPL".into()])
        .await
        .unwrap();
    assert!(
        client
            .view(StreamService::LeveloneEquities, "0,1,x".into())
            .await
            .is_err()
    );
    client
        .view(StreamService::LeveloneEquities, "0,1,2".into())
        .await
        .unwrap();
    client.disconnect().await;
    let view = server.await.unwrap();
    let sent = &view["requests"][0];
    assert_eq!(sent["command"], "VIEW");
    assert_eq!(sent["service"], "LEVELONE_EQUITIES");
    assert_eq!(sent["parameters"]["fields"], "0,1,2");
    assert!(sent["parameters"].get("keys").is_none());
}

/// A stream client whose token refreshes go to `token_url` and which
/// reconnects a few times.
fn refreshing_client(url: String, token_url: String) -> (StreamClient, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tokens.json");
    FileTokenStore::new(path.clone())
        .save(&TokenSet::new(
            "old_access".into(),
            "refresh".into(),
            "".into(),
            "Bearer".into(),
            1800,
            "".into(),
            jiff::Timestamp::now(),
        ))
        .unwrap();
    let auth = AuthManager::new(OAuthConfig {
        app_key: "k".repeat(32),
        app_secret: "s".repeat(16),
        tokens_file: path,
        token_store_kind: TokenStoreKind::File,
        token_url,
        auto_refresh: false,
        ..Default::default()
    })
    .unwrap();
    let mut config = StreamConfig {
        websocket_url: url,
        ..Default::default()
    };
    config.reconnect.initial_backoff = Duration::from_millis(10);
    config.reconnect.max_backoff = Duration::from_millis(20);
    config.reconnect.max_retries = Some(5);
    (
        StreamClient::new(config, auth, StreamerIdentity::new("customer", "correl")).unwrap(),
        dir,
    )
}

/// Schwab answers a stale token with login code 3 and asks for a new one:
/// the client refreshes exactly that token and logs in again, rather than
/// ending a stream that was healthy for hours.
#[tokio::test]
async fn a_login_denied_on_reconnect_is_retried_with_a_refreshed_token() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let tokens = MockServer::start().await;
    Mock::given(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "new_access", "refresh_token": "refresh",
            "token_type": "Bearer", "expires_in": 1800
        })))
        .expect(1)
        .mount(&tokens)
        .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = refreshing_client(
        format!("ws://{}", listener.local_addr().unwrap()),
        format!("{}/oauth/token", tokens.uri()),
    );
    let server = tokio::spawn(async move {
        // Healthy, then dropped.
        drop(login(&listener).await);
        // Denied with the old token.
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let req = request(&mut ws).await;
        assert_eq!(
            req["requests"][0]["parameters"]["Authorization"],
            "old_access"
        );
        ws.send(Message::Text(
            json!({"response":[ack(&req,3)]}).to_string().into(),
        ))
        .await
        .unwrap();
        drop(ws);
        // Accepted with the refreshed one.
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let req = request(&mut ws).await;
        assert_eq!(
            req["requests"][0]["parameters"]["Authorization"],
            "new_access"
        );
        ws.send(Message::Text(
            json!({"response":[ack(&req,0)]}).to_string().into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });
    client.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = client.status();
            if status.ready && status.generation >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(client.status().ended.is_none());
    client.disconnect().await;
    server.await.unwrap();
    tokens.verify().await;
}

/// On a new session, data that arrives while subscriptions replay is the
/// first full snapshot of each key: it is delivered once the session is
/// ready. A service Schwab refuses on replay is dropped from the tracker,
/// and its refusal delivered, instead of failing every reconnect.
#[tokio::test]
async fn replay_delivers_its_snapshots_and_drops_a_refused_service() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 64);
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        for _ in 0..2 {
            let req = request(&mut ws).await;
            ws.send(Message::Text(
                json!({"response":[ack(&req,0)]}).to_string().into(),
            ))
            .await
            .unwrap();
        }
        drop(ws);
        let mut ws = login(&listener).await;
        // One service at a time, in a stable order.
        let chart = request(&mut ws).await;
        assert_eq!(chart["requests"][0]["service"], "CHART_EQUITY");
        ws.send(Message::Text(
            json!({"response":[ack(&chart,21)]}).to_string().into(),
        ))
        .await
        .unwrap();
        let quotes = request(&mut ws).await;
        assert_eq!(quotes["requests"][0]["service"], "LEVELONE_EQUITIES");
        // The snapshot can precede the acknowledgement.
        ws.send(Message::Text(
            json!({"data":[{"service":"LEVELONE_EQUITIES","timestamp":1,"command":"ADD",
                "content":[{"key":"AAPL","1":150.25}]}]})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        ws.send(Message::Text(
            json!({"response":[ack(&quotes,0)]}).to_string().into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });
    client.connect().await.unwrap();
    let mut rx = client.get_receiver().unwrap();
    client
        .subscribe(StreamService::LeveloneEquities, vec!["AAPL".into()])
        .await
        .unwrap();
    client
        .subscribe(StreamService::ChartEquity, vec!["AAPL".into()])
        .await
        .unwrap();
    let mut snapshot = false;
    let mut refusal = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(snapshot && refusal) {
            match rx.recv().await.unwrap() {
                StreamMessage::Data(data) => {
                    snapshot |= data.data.iter().any(|d| d.service == "LEVELONE_EQUITIES")
                }
                StreamMessage::Response(response) => {
                    refusal |= response
                        .response
                        .iter()
                        .any(|r| r.service == "CHART_EQUITY" && r.content.code == 21)
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(
        !client
            .confirmed_subscriptions()
            .contains_key("CHART_EQUITY")
    );
    assert!(client.status().ready);
    client.disconnect().await;
    server.await.unwrap();
}

#[tokio::test]
async fn replay_keeps_service_on_transient_error_24() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tokens.json");
    FileTokenStore::new(path.clone())
        .save(&TokenSet::new(
            "access".into(),
            "refresh".into(),
            "".into(),
            "Bearer".into(),
            1800,
            "".into(),
            jiff::Timestamp::now(),
        ))
        .unwrap();
    let auth = AuthManager::new(OAuthConfig {
        app_key: "k".repeat(32),
        app_secret: "s".repeat(16),
        tokens_file: path,
        token_store_kind: TokenStoreKind::File,
        auto_refresh: false,
        ..Default::default()
    })
    .unwrap();
    let mut cfg = StreamConfig {
        websocket_url: format!("ws://{}", listener.local_addr().unwrap()),
        channel_kind: ChannelKind::Bounded(64),
        ..Default::default()
    };
    cfg.reconnect.initial_backoff = Duration::from_millis(10);
    cfg.reconnect.max_backoff = Duration::from_millis(20);
    cfg.reconnect.max_retries = Some(3);
    let client = StreamClient::new(cfg, auth, StreamerIdentity::new("customer", "correl")).unwrap();
    let (saw_24_tx, saw_24_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        let req = request(&mut ws).await;
        ws.send(Message::Text(
            json!({"response":[ack(&req,0)]}).to_string().into(),
        ))
        .await
        .unwrap();
        drop(ws);
        // First reconnect: transient failure 24 must fail reconnect without marking ready.
        let mut ws = login(&listener).await;
        let chart = request(&mut ws).await;
        assert_eq!(chart["requests"][0]["service"], "CHART_EQUITY");
        ws.send(Message::Text(
            json!({"response":[ack(&chart,24)]}).to_string().into(),
        ))
        .await
        .unwrap();
        let _ = saw_24_tx.send(());
        drop(ws);
        // Second reconnect: ack succeeds (code 26), stream finally becomes ready.
        let mut ws = login(&listener).await;
        let chart = request(&mut ws).await;
        assert_eq!(chart["requests"][0]["service"], "CHART_EQUITY");
        ws.send(Message::Text(
            json!({"response":[ack(&chart,26)]}).to_string().into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });
    client.connect().await.unwrap();
    let mut rx = client.get_receiver().unwrap();
    client
        .subscribe(StreamService::ChartEquity, vec!["AAPL".into()])
        .await
        .unwrap();
    saw_24_rx.await.unwrap();
    // While transient error 24 keeps failing replay, subscription is retained
    // and stream must NOT claim ready for the unacknowledged session.
    assert!(
        client
            .confirmed_subscriptions()
            .contains_key("CHART_EQUITY")
    );
    // Wait for the retry reconnect that gets code 26 to become ready.
    let mut saw_unready = false;
    let mut ready_gen = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(msg) = rx.recv().await {
            if let StreamMessage::State(state) = msg {
                if !state.ready && state.generation >= 2 {
                    saw_unready = true;
                }
                if state.ready && state.generation >= 3 {
                    ready_gen = Some(state.generation);
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(saw_unready, "session must remain not-ready on transient 24");
    assert!(ready_gen.is_some(), "retry reconnect must recover to ready");
    assert!(
        client
            .confirmed_subscriptions()
            .contains_key("CHART_EQUITY")
    );
    client.disconnect().await;
    server.await.unwrap();
}

/// Schwab says why before it closes a session normally; the stream ends
/// with that reason and its receiver ends after reporting it.
#[tokio::test]
async fn a_replaced_session_ends_the_stream_and_its_receiver() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        ws.send(Message::Text(
            json!({"response":[{"service":"ADMIN","command":"LOGIN","requestid":"0",
                "SchwabClientCorrelId":"correl","timestamp":1,
                "content":{"code":12,"msg":"another session took over"}}]})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        ws.close(None).await.unwrap();
    });
    client.connect().await.unwrap();
    let mut rx = client.get_receiver().unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Some(StreamMessage::State(status)) if status.ended.is_some() => {
                    return status.ended.unwrap();
                }
                Some(_) => continue,
                None => panic!("the end is reported before the receiver ends"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(ended, rustyschwab::types::streaming::StreamEnd::Replaced);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .is_none()
    );
    server.await.unwrap();
}

/// Request ids count up as numeric strings, as Schwab's guide documents
/// them, and an acknowledgement that echoes the id as a number resolves.
#[tokio::test]
async fn request_ids_count_up_and_a_numeric_echo_resolves() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let login = request(&mut ws).await;
        assert_eq!(login["requests"][0]["requestid"], "1");
        ws.send(Message::Text(
            json!({"response":[ack(&login,0)]}).to_string().into(),
        ))
        .await
        .unwrap();
        let subscribe = request(&mut ws).await;
        assert_eq!(subscribe["requests"][0]["requestid"], "2");
        let mut numeric = ack(&subscribe, 0);
        numeric["requestid"] = 2.into();
        ws.send(Message::Text(
            json!({"response":[numeric]}).to_string().into(),
        ))
        .await
        .unwrap();
        let _ = ws.next().await;
    });
    client.connect().await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(1),
        client.subscribe(StreamService::LeveloneEquities, vec!["AAPL".into()]),
    )
    .await
    .unwrap()
    .unwrap();
    client.disconnect().await;
    server.await.unwrap();
}

/// A session-ending code is honoured when Schwab sends it as a `notify`
/// notice rather than a response.
#[tokio::test]
async fn a_replaced_notice_in_a_notify_frame_ends_the_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        ws.send(Message::Text(
            json!({"notify":[{"service":"ADMIN",
                "content":{"code":12,"msg":"another session took over"}}]})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        ws.close(None).await.unwrap();
    });
    client.connect().await.unwrap();
    let mut rx = client.get_receiver().unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Some(StreamMessage::State(status)) if status.ended.is_some() => {
                    return status.ended.unwrap();
                }
                Some(_) => continue,
                None => panic!("the end is reported before the receiver ends"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(ended, rustyschwab::types::streaming::StreamEnd::Replaced);
    server.await.unwrap();
}

/// `max_retries` counts failed attempts in a row: with a limit of one, a
/// stream that drops twice but logs in again in between keeps going.
#[tokio::test]
async fn a_session_that_logs_in_starts_the_retry_count_over() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let (third, logged_in) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        drop(login(&listener).await);
        drop(login(&listener).await);
        let mut ws = login(&listener).await;
        third.send(()).unwrap();
        let _ = ws.next().await;
    });
    client.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), logged_in)
        .await
        .expect("the stream gave up after its second drop")
        .unwrap();
    client.disconnect().await;
    server.await.unwrap();
}

/// The one retry on a fresh token is for a denial that persists, not a budget
/// for the stream's whole life: a stream that logs in again in between gets
/// it again the next time Schwab refuses a token.
#[tokio::test]
async fn a_second_login_denial_much_later_is_retried_too() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let tokens = MockServer::start().await;
    Mock::given(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "new_access", "refresh_token": "refresh",
            "token_type": "Bearer", "expires_in": 1800
        })))
        .expect(2)
        .mount(&tokens)
        .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = refreshing_client(
        format!("ws://{}", listener.local_addr().unwrap()),
        format!("{}/oauth/token", tokens.uri()),
    );
    async fn deny(listener: &TcpListener) {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let req = request(&mut ws).await;
        ws.send(Message::Text(
            json!({"response":[ack(&req,3)]}).to_string().into(),
        ))
        .await
        .unwrap();
    }
    let server = tokio::spawn(async move {
        drop(login(&listener).await); // healthy, then dropped
        deny(&listener).await; // denied: refresh and retry
        drop(login(&listener).await); // logged in again, then dropped
        deny(&listener).await; // denied again, much later: refresh and retry
        let _ws = login(&listener).await;
        std::future::pending::<()>().await;
    });
    client.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = client.status();
            assert!(
                status.ended.is_none(),
                "the stream must not end: {:?}",
                status.ended
            );
            if status.ready && status.generation >= 5 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    client.disconnect().await;
    server.abort();
    tokens.verify().await;
}

#[tokio::test]
async fn combined_stream_frame_dispatches_response_notify_and_data_in_order() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 64);
    let server = tokio::spawn(async move {
        let mut ws = login(&listener).await;
        let req = request(&mut ws).await;
        // Single combined frame carrying response, notify, and data together.
        let combined = json!({
            "response": [ack(&req, 26)],
            "notify": [{"heartbeat": "123"}],
            "data": [{
                "service": "LEVELONE_EQUITIES",
                "timestamp": 1,
                "command": "SUBS",
                "content": [{"key": "AAPL", "1": 100.0}]
            }]
        });
        ws.send(Message::Text(combined.to_string().into()))
            .await
            .unwrap();
        let _ = ws.next().await;
    });
    client.connect().await.unwrap();
    let mut rx = client.get_receiver().unwrap();
    client
        .subscribe(StreamService::LeveloneEquities, vec!["AAPL".into()])
        .await
        .unwrap();
    let mut order = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while order.len() < 3 {
            match rx.recv().await.unwrap() {
                StreamMessage::Response(_) => order.push("response"),
                StreamMessage::Notify(_) => order.push("notify"),
                StreamMessage::Data(_) => order.push("data"),
                StreamMessage::State(_) => {}
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(order, vec!["response", "notify", "data"]);
    client.disconnect().await;
    server.await.unwrap();
}

#[tokio::test]
async fn login_transient_code_returns_connection_failed_not_auth_failed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let req = request(&mut ws).await;
        ws.send(Message::Text(
            json!({"response":[ack(&req, 11)]}).to_string().into(),
        ))
        .await
        .unwrap();
    });
    let err = client.connect().await.unwrap_err();
    assert!(
        matches!(
            err,
            rustyschwab::Error::Stream(rustyschwab::error::StreamError::ConnectionFailed(_))
        ),
        "expected ConnectionFailed for transient login code 11, got {err:?}"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn disconnect_followed_immediately_by_connect_succeeds_without_lease_busy() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (client, _dir) = client(format!("ws://{}", listener.local_addr().unwrap()), 16);
    let server = tokio::spawn(async move {
        let _ws1 = login(&listener).await;
        let _ws2 = login(&listener).await;
        std::future::pending::<()>().await;
    });
    client.connect().await.unwrap();
    client.disconnect().await;
    client.connect().await.unwrap();
    client.disconnect().await;
    server.abort();
}

#[tokio::test]
async fn streamer_info_provider_refreshes_on_reconnect_and_validates_url() {
    use rustyschwab::{auth::OAuthConfig, config::StreamConfig, types::accounts::StreamerInfo};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let u1 = format!("ws://{}", l1.local_addr().unwrap());
    let u2 = format!("ws://{}", l2.local_addr().unwrap());
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let calls_cb = calls.clone();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tokens.json");
    FileTokenStore::new(path.clone())
        .save(&TokenSet::new(
            "access".into(),
            "refresh".into(),
            "".into(),
            "Bearer".into(),
            1800,
            "".into(),
            jiff::Timestamp::now(),
        ))
        .unwrap();
    let auth = rustyschwab::auth::AuthManager::new(OAuthConfig {
        app_key: "12345678901234567890123456789012".into(),
        app_secret: "1234567890123456".into(),
        tokens_file: path,
        token_store_kind: rustyschwab::auth::TokenStoreKind::File,
        auto_refresh: false,
        ..Default::default()
    })
    .unwrap();
    let mut cfg = StreamConfig::default();
    cfg.set_socket_url(&u1).unwrap();
    cfg.reconnect.initial_backoff = Duration::from_millis(20);
    cfg.reconnect.max_backoff = Duration::from_millis(50);
    let client = rustyschwab::StreamClient::builder()
        .config(cfg)
        .auth_manager(auth)
        .streamer_info_provider(move || {
            let n = calls_cb.fetch_add(1, Ordering::SeqCst);
            let url = if n == 0 { u1.clone() } else { u2.clone() };
            async move {
                let info: StreamerInfo = serde_json::from_value(json!({
                    "streamerSocketUrl": url,
                    "schwabClientCustomerId": "cust",
                    "schwabClientCorrelId": "correl",
                    "schwabClientChannel": "N9",
                    "schwabClientFunctionId": "APIAPP"
                }))
                .unwrap();
                Ok(info)
            }
        })
        .build()
        .unwrap();
    let server = tokio::spawn(async move {
        let ws1 = login(&l1).await;
        drop(ws1);
        let _ws2 = login(&l2).await;
        std::future::pending::<()>().await;
    });
    client.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while calls.load(Ordering::SeqCst) < 2 || !client.status().ready {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    client.disconnect().await;
    server.abort();
}
