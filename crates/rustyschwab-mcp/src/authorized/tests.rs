use super::*;
use crate::policy::tests::{order, policy};
use crate::policy::{INTENT_TAG_PREFIX, intent_tag};
/// A hold is bounded, opt-in, and only ever for the approval.
#[tokio::test]
async fn a_submission_holds_for_the_operator_and_for_nothing_else() {
    let wait = |value: Value| approval_wait(&serde_json::json!({"wait_ms": value}));
    assert!(approval_wait(&serde_json::json!({})).unwrap().is_none());
    assert!(wait(Value::Null).unwrap().is_none());
    assert!(wait(0.into()).unwrap().is_none());
    assert_eq!(
        wait(MAX_APPROVAL_WAIT_MS.into()).unwrap(),
        Some(Duration::from_millis(MAX_APPROVAL_WAIT_MS))
    );
    for over in [
        (MAX_APPROVAL_WAIT_MS + 1).into(),
        (-1).into(),
        "soon".into(),
    ] {
        assert_eq!(
            wait(over).unwrap_err().code,
            FailureCode::InvalidArguments,
            "wait_ms must be a bounded number of milliseconds"
        );
    }

    let (_dir, server) = authorized_as(
        Switches {
            trading: true,
            cancel: true,
        },
        policy(),
    );
    let ctx = crate::testing::call_context();
    let args = serde_json::json!({"account_hash":"A","order":order("2".into())});
    let digest = intent_digest("place_order", &args);

    // An unapproved intent is still denied when the hold runs out, and
    // the hold is what was asked for, not what the operator takes.
    let started = Instant::now();
    let unapproved = server
        .await_approval(
            "place_order",
            &args,
            &digest,
            Duration::from_millis(0),
            &ctx,
        )
        .await
        .unwrap_err();
    assert_eq!(unapproved.code, FailureCode::ApprovalRequired);
    assert_eq!(unapproved.intent_digest.as_deref(), Some(digest.as_str()));
    assert!(started.elapsed() < Duration::from_secs(1));

    // A denial only the caller can fix never holds, however long it asked.
    let mut oversized = args.clone();
    oversized["order"]["orderLegCollection"][0]["quantity"] = "3".into();
    oversized["wait_ms"] = MAX_APPROVAL_WAIT_MS.into();
    let started = Instant::now();
    let Err(Refusal::Failure(denied)) = server.dispatch("place_order", oversized, &ctx).await
    else {
        panic!("a risk denial is a failure the model reads");
    };
    assert_eq!(denied.code, FailureCode::RiskDenied);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "held on a denial"
    );
    assert!(server.audit.records().await.unwrap().is_empty());

    // An approval that lands while the call holds is picked up.
    let approving = server.audit.clone();
    let landing = digest.clone();
    tokio::spawn(async move {
        approving
            .approve(
                "desk",
                &landing,
                "operator",
                jiff::Timestamp::now().as_second() + 60,
            )
            .await
            .unwrap();
    });
    let approved = server
        .await_approval("place_order", &args, &digest, Duration::from_secs(10), &ctx)
        .await
        .unwrap();
    assert!(approved.approved_intents.contains(&digest));

    // A runtime delegation upgrade to Autonomous unblocks await_approval without
    // requiring an explicit per-intent approval.
    let mut delegated_policy = policy();
    delegated_policy.max_delegation = Some(crate::delegation::Mode::Autonomous);
    let (_dir2, delegated_server) = authorized_as(
        Switches {
            trading: true,
            cancel: true,
        },
        delegated_policy.clone(),
    );
    let args_delegated = serde_json::json!({"account_hash":"A","order":order("1".into())});
    let digest_delegated = intent_digest("place_order", &args_delegated);
    let audit_for_delegation = delegated_server.audit.clone();
    tokio::spawn(async move {
        crate::delegation::grant(
            &audit_for_delegation,
            &delegated_policy,
            crate::delegation::Mode::Autonomous,
            None,
            "operator",
        )
        .await
        .unwrap();
    });
    let upgraded = delegated_server
        .await_approval(
            "place_order",
            &args_delegated,
            &digest_delegated,
            Duration::from_secs(10),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!upgraded.approval_applies("place_order", &args_delegated));
}
/// A desk whose `cancel_order` reaches its audit record and is then
/// refused by the server's cancel switch, without a network: a write
/// that runs to an outcome. Its calls are limited to ten seconds.
fn writing_desk(stalls: Stalls) -> (tempfile::TempDir, AuthorizedServer) {
    let switches = Switches {
        trading: false,
        cancel: false,
    };
    let (dir, mut server) = authorized_as(switches, policy());
    server.call_timeout = Duration::from_secs(10);
    server.stalls = stalls;
    (dir, server)
}
/// What the model reads from a `cancel_order` on `server`, and how long
/// the call took.
async fn cancel(server: &AuthorizedServer) -> (Value, Duration) {
    let started = tokio::time::Instant::now();
    let args = serde_json::json!({"account_hash": "A", "order_id": "9"});
    let result = crate::testing::call_tool(server, "cancel_order", args)
        .await
        .unwrap();
    (crate::testing::reading(&result), started.elapsed())
}
/// A call that runs out of time with its write handed off is told to
/// reconcile that attempt, whichever wait the limit cut: the write
/// itself, or anything the call still does after it. The write runs to
/// its outcome.
#[tokio::test(start_paused = true)]
async fn a_call_out_of_time_after_its_write_is_handed_off_is_told_to_reconcile() {
    // The write is still running at the limit.
    let (_dir, server) = writing_desk(Stalls {
        write: Duration::from_secs(30),
        ..Stalls::default()
    });
    let (late, took) = cancel(&server).await;
    assert_eq!(took, Duration::from_secs(10));
    assert_eq!(late["error"]["code"], "reconciliation_required", "{late}");
    let records = server.audit.records().await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(late["error"]["attemptId"], records[0].attempt_id.as_str());
    assert_eq!(
        late["error"]["intentDigest"],
        records[0].request["intentDigest"]
    );
    assert!(records[0].outcome.is_none(), "the write is under way");
    tokio::time::sleep(Duration::from_secs(30)).await;
    let records = server.audit.records().await.unwrap();
    assert!(records[0].outcome.is_some(), "the write ran to its outcome");

    // The write has finished and the call is held up afterwards: the
    // answer is still about the attempt, never "nothing was sent".
    let (_dir, server) = writing_desk(Stalls {
        answered: Duration::from_secs(30),
        ..Stalls::default()
    });
    let (late, took) = cancel(&server).await;
    assert_eq!(took, Duration::from_secs(10));
    assert_eq!(late["error"]["code"], "reconciliation_required", "{late}");
    let records = server.audit.records().await.unwrap();
    assert_eq!(late["error"]["attemptId"], records[0].attempt_id.as_str());
    assert!(records[0].outcome.is_some());
}
/// The limit does not interrupt an audit record's commit. A call whose
/// deadline passes inside it still hands the write off, and is then told
/// to reconcile the attempt the journal holds: never that nothing was
/// sent.
#[tokio::test(start_paused = true)]
async fn a_call_out_of_time_inside_its_audit_commit_still_hands_the_write_off() {
    let (_dir, server) = writing_desk(Stalls {
        committed: Duration::from_secs(30),
        ..Stalls::default()
    });
    let (late, took) = cancel(&server).await;
    assert_eq!(
        took,
        Duration::from_secs(30),
        "answered as the commit returns"
    );
    assert_eq!(late["error"]["code"], "reconciliation_required", "{late}");
    let records = server.audit.records().await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(late["error"]["attemptId"], records[0].attempt_id.as_str());
    // The journal agrees: the attempt exists, and its write finishes.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let records = server.audit.records().await.unwrap();
    assert!(records[0].outcome.is_some(), "the write ran to its outcome");
}
/// A call that runs out of time before its audit record has handed
/// nothing off, and nothing is recorded or sent for it afterwards.
#[tokio::test(start_paused = true)]
async fn a_call_out_of_time_before_its_audit_record_has_sent_nothing() {
    let (_dir, mut server) = authorized_as(
        Switches {
            trading: true,
            cancel: true,
        },
        policy(),
    );
    server.call_timeout = Duration::from_secs(10);
    let started = tokio::time::Instant::now();
    let args = serde_json::json!({
        "account_hash": "A", "order": order("2".into()), "wait_ms": MAX_APPROVAL_WAIT_MS,
    });
    let result = crate::testing::call_tool(&server, "place_order", args)
        .await
        .unwrap();
    let late = crate::testing::reading(&result);
    assert_eq!(started.elapsed(), Duration::from_secs(10));
    assert_eq!(late["error"]["code"], "timeout", "{late}");
    assert!(late["error"].get("attemptId").is_none(), "{late}");
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(server.audit.records().await.unwrap().is_empty());
}
/// `check_order` is judged under the principal, durable approvals
/// included, reports every reason at once, and audits nothing.
#[tokio::test]
async fn check_order_reports_the_principal_verdict_without_dispatching() {
    let (_dir, server) = authorized();
    let verdict = |result: McpResult<ToolResult>| {
        let result = result.unwrap();
        assert!(!result.is_error, "{result:?}");
        serde_json::from_str::<Value>(crate::contract::first_text(&result).unwrap()).unwrap()
    };
    let args = serde_json::json!({"account_hash":"A","order":order("2".into())});
    let placement = intent_digest("place_order", &args);
    let pending = verdict(crate::testing::call_tool(&server, "check_order", args.clone()).await);
    assert_eq!(pending["allowed"], false);
    let codes = |v: &Value| {
        v["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["code"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    // Approval first, then the trading switch, which tests leave off.
    assert_eq!(codes(&pending), ["approval_required", "not_permitted"]);
    assert_eq!(pending["reasons"][0]["intentDigest"], placement);
    assert_eq!(pending["intentDigest"], placement);
    assert_eq!(pending["tag"], intent_tag(&placement));
    assert_eq!(
        pending["exposure"],
        serde_json::json!({"quantity":"2","notional":"100"})
    );
    assert_eq!(
        pending["limits"],
        serde_json::json!({"maxQuantity":"2","maxNotional":"100"})
    );
    assert_eq!(pending["requiresApproval"], true);
    assert_eq!(pending["approved"], false);
    assert_eq!(pending["tradingEnabled"], false);

    server
        .audit
        .approve(
            "desk",
            &placement,
            "operator",
            jiff::Timestamp::now().as_second() + 60,
        )
        .await
        .unwrap();
    let approved = verdict(crate::testing::call_tool(&server, "check_order", args.clone()).await);
    assert_eq!(approved["approved"], true);
    assert_eq!(codes(&approved), ["not_permitted"]);
    assert!(server.audit.records().await.unwrap().is_empty());

    // A submission refused before sending leaves the one-use approval
    // unspent, so it goes through once trading is switched on.
    let refused = crate::testing::call_tool(&server, "place_order", args.clone())
        .await
        .unwrap();
    assert_eq!(
        refused.structured_content.unwrap()["error"]["code"],
        "not_permitted"
    );
    assert!(server.audit.records().await.unwrap().is_empty());
    assert!(server.audit.is_approved("desk", &placement).await.unwrap());

    // An `order_id` makes it a replacement, which this principal lacks.
    let mut replacing = args.clone();
    replacing["order_id"] = "1".into();
    let replacement = verdict(crate::testing::call_tool(&server, "check_order", replacing).await);
    assert_eq!(
        replacement["intentDigest"],
        intent_digest(
            "replace_order",
            &serde_json::json!({"account_hash":"A","order_id":"1","order":order("2".into())})
        )
    );
    assert_eq!(
        codes(&replacement),
        ["not_permitted", "approval_required", "not_permitted"]
    );
    // The operator's queue holds what this principal could spend: the
    // placement it holds the tool for, not the replacement it lacks.
    let queued = server.audit.intents(None, 0, 10).await.unwrap();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert_eq!(queued[0].tool, "place_order");

    // The tool's own arguments are the caller's problem, not a verdict.
    let denied = crate::testing::call_tool(
        &server,
        "check_order",
        serde_json::json!({"account_hash":"B","order":order("2".into())}),
    )
    .await
    .unwrap();
    assert!(denied.is_error);
    assert_eq!(
        denied.structured_content.unwrap()["error"]["code"],
        "not_permitted"
    );
    let malformed = crate::testing::call_tool(
        &server,
        "check_order",
        serde_json::json!({"account_hash":"A","order":{"orderType":"LIMIT"}}),
    )
    .await
    .unwrap();
    assert!(malformed.is_error);
    assert_eq!(
        malformed.structured_content.unwrap()["error"]["code"],
        "invalid_arguments"
    );
}
/// The status a principal sees carries its own policy, and an operator
/// halt shows up as inadmissible trading whose reason a scoped
/// principal is not told.
#[tokio::test]
async fn server_status_carries_the_principal_and_the_halt() {
    let (_dir, server) = authorized();
    let denied = crate::testing::call_tool(&server, "get_server_status", serde_json::json!({}))
        .await
        .unwrap();
    assert!(denied.is_error, "not in the tool allowlist");
    assert_eq!(
        denied.structured_content.unwrap()["error"]["code"],
        "not_permitted"
    );

    let mut policy = policy();
    policy.tools.insert("get_server_status".into());
    let server = AuthorizedServer::new(
        server.inner.backend().clone(),
        Switches::default(),
        policy.clone(),
    );
    server
        .inner
        .backend()
        .trading()
        .halt_submissions("desk review", "operator")
        .await
        .unwrap();
    let result = crate::testing::call_tool(&server, "get_server_status", serde_json::json!({}))
        .await
        .unwrap();
    assert!(!result.is_error, "{result:?}");
    let status: Value =
        serde_json::from_str(crate::contract::first_text(&result).unwrap()).unwrap();
    assert_eq!(status["principal"]["name"], "desk");
    assert_eq!(status["principal"]["accounts"], serde_json::json!(["A"]));
    assert_eq!(status["principal"]["maxQuantity"], "2");
    assert_eq!(status["principal"]["requireApproval"], true);
    let tools = status["principal"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t == "place_order"), "{tools:?}");
    assert!(tools.windows(2).all(|w| w[0].as_str() < w[1].as_str()));
    // The halt is visible; the operator's words, which a control writes
    // with another account's equity, loss and cap, are not.
    assert_eq!(
        status["trading"]["operatorHalt"],
        crate::status::HALT_WITHHELD
    );
    assert_eq!(status["trading"]["admissible"], false);
    assert_eq!(status["readiness"]["tradingReady"], false);

    // A principal granted every account is operator-grade and reads it.
    let mut all = policy.clone();
    all.tools.insert("get_server_status".into());
    all.accounts.clear();
    all.all_accounts = true;
    let server = AuthorizedServer::new(server.inner.backend().clone(), Switches::default(), all);
    let result = crate::testing::call_tool(&server, "get_server_status", serde_json::json!({}))
        .await
        .unwrap();
    let status: Value =
        serde_json::from_str(crate::contract::first_text(&result).unwrap()).unwrap();
    assert_eq!(status["trading"]["operatorHalt"], "desk review");
}
/// A server whose token file and journal live in the returned
/// directory, which removes them when the test drops it.
fn authorized() -> (tempfile::TempDir, AuthorizedServer) {
    authorized_as(Switches::default(), policy())
}
fn authorized_as(
    switches: Switches,
    policy: PrincipalPolicy,
) -> (tempfile::TempDir, AuthorizedServer) {
    authorized_on(switches, policy, Arc::new(rustyschwab::clock::SystemClock))
}
/// A live server dates what it keeps by its client's clock: the
/// backend's now, the principal's audit records, and the end of an
/// approval the client's user gives.
#[tokio::test]
async fn a_live_server_dates_what_it_keeps_by_its_clients_clock() {
    use rustyschwab::clock::ManualClock;
    let start = jiff::Timestamp::from_millisecond(1_800_000_000_000).unwrap();
    let (_dir, server) = authorized_on(
        Switches::default(),
        policy(),
        Arc::new(ManualClock::new(start)),
    );
    assert_eq!(server.inner.backend().now().await.unwrap(), start);
    assert_eq!(
        server.client_approval_expires_at(),
        start.as_second() + CLIENT_APPROVAL_SECS
    );
    let id = server
        .audit
        .begin_once("desk", "get_quotes", serde_json::json!({}), None)
        .await
        .unwrap();
    assert_eq!(
        server.audit.record(&id).await.unwrap().unwrap().created_at,
        start.as_millisecond()
    );
}
/// `get_server_status` reports the client's clock as the server's time,
/// and a delegation in force until the millisecond before it ends.
#[tokio::test]
async fn the_status_judges_a_delegation_by_the_clients_clock() {
    use rustyschwab::clock::ManualClock;
    let start = jiff::Timestamp::from_millisecond(1_800_000_000_000).unwrap();
    let clock = Arc::new(ManualClock::new(start));
    let desk: PrincipalPolicy = serde_json::from_value(serde_json::json!({
        "name": "desk", "token_sha256": "a".repeat(64),
        "tools": ["get_server_status", "place_order"], "accounts": ["A"],
        "max_quantity": "2", "max_notional": "100", "price_collar_bps": 500,
        "require_approval": true, "max_delegation": {"mode": "autonomous"}}))
    .unwrap();
    let (_dir, server) = authorized_on(Switches::default(), desk.clone(), clock.clone());
    let until = start.as_millisecond() + 1;
    crate::delegation::grant(
        &server.audit,
        &desk,
        crate::delegation::Mode::Autonomous,
        Some(until),
        "ops",
    )
    .await
    .unwrap();
    for (at, needs_approval) in [(until - 1, false), (until, true), (until + 1, true)] {
        clock.set(jiff::Timestamp::from_millisecond(at).unwrap());
        let result = crate::testing::call_tool(&server, "get_server_status", serde_json::json!({}))
            .await
            .unwrap();
        let status: Value =
            serde_json::from_str(crate::contract::first_text(&result).unwrap()).unwrap();
        assert_eq!(status["serverTime"]["epochMs"], at, "at {at}");
        assert_eq!(
            status["principal"]["requireApproval"], needs_approval,
            "at {at}"
        );
    }
}
/// [`authorized_as`], its client and state on `clock`.
fn authorized_on(
    switches: Switches,
    policy: PrincipalPolicy,
    clock: Arc<dyn rustyschwab::clock::Clock>,
) -> (tempfile::TempDir, AuthorizedServer) {
    let dir = tempfile::tempdir().unwrap();
    let client = rustyschwab::SchwabClient::new(
        rustyschwab::config::ConfigBuilder::new()
            .oauth(rustyschwab::OAuthConfig {
                app_key: "k".repeat(32),
                app_secret: "s".repeat(16),
                token_store_kind: rustyschwab::auth::TokenStoreKind::File,
                tokens_file: dir.path().join("tokens.json"),
                ..Default::default()
            })
            .streaming(None)
            .clock(clock)
            .build()
            .unwrap(),
    )
    .unwrap();
    let server = AuthorizedServer::new(Backend::Live(Arc::new(client)), switches, policy);
    (dir, server)
}
/// Denials reach the model as `isError` results it can read, never as
/// JSON-RPC errors, and carry the code and intent digest it needs next.
#[tokio::test]
async fn denials_are_structured_tool_results() {
    let (_dir, server) = authorized();
    let error = |result: McpResult<ToolResult>| {
        let result = result.expect("denial is a tool result");
        assert!(result.is_error);
        let text: Value =
            serde_json::from_str(crate::contract::first_text(&result).unwrap()).unwrap();
        let body = result.structured_content.unwrap();
        assert_eq!(text, body);
        body["error"].clone()
    };
    let unlisted = error(
        crate::testing::call_tool(&server, "get_quote", serde_json::json!({"symbol":"AAPL"})).await,
    );
    assert_eq!(unlisted["code"], "not_permitted");
    assert_eq!(unlisted["retryable"], false);
    assert_eq!(unlisted["disposition"], "not_permitted");
    let foreign = error(
        crate::testing::call_tool(
            &server,
            "get_account",
            serde_json::json!({"account_hash":"B","include_positions":false}),
        )
        .await,
    );
    assert_eq!(foreign["code"], "not_permitted");
    let args = serde_json::json!({"account_hash":"A","order":{"orderStrategyType":"SINGLE","orderType":"LIMIT","session":"NORMAL","duration":"DAY","price":"50","orderLegCollection":[{"quantity":"2","instruction":"BUY","instrument":{"symbol":"AAPL","assetType":"EQUITY"}}]}});
    let pending = error(crate::testing::call_tool(&server, "place_order", args.clone()).await);
    assert_eq!(pending["code"], "approval_required");
    assert_eq!(pending["disposition"], "ask_operator");
    assert_eq!(pending["intentDigest"], intent_digest("place_order", &args));
    // Recorded so the operator can review the order, not a bare digest.
    let awaiting = server.audit.intents(None, 0, 10).await.unwrap();
    assert_eq!(awaiting.len(), 1);
    assert_eq!(awaiting[0].digest, intent_digest("place_order", &args));
    assert!(
        crate::approvals::describe(&awaiting[0].tool, &awaiting[0].arguments)
            .contains("BUY 2 AAPL (EQUITY) LIMIT @ 50")
    );
    // Arguments the macro cannot extract are normalized into the contract.
    let malformed = error(
        crate::testing::call_tool(
            &server,
            "stream_snapshot",
            serde_json::json!({"service": "NOT_A_SERVICE"}),
        )
        .await,
    );
    assert_eq!(malformed["code"], "invalid_arguments");
    // A write's undeclared argument would change its digest unseen.
    let mut padded = args.clone();
    padded["nonce"] = "x".into();
    let padded = error(crate::testing::call_tool(&server, "place_order", padded).await);
    assert_eq!(padded["code"], "invalid_arguments");
    // A tool that does not exist at all is a protocol error.
    assert!(
        crate::testing::call_tool(&server, "no_such_tool", serde_json::json!({}))
            .await
            .is_err()
    );
}
/// A principal with a call limit is told to slow down, not refused.
#[tokio::test]
async fn a_principal_call_limit_answers_rate_limited() {
    let mut limited = policy();
    limited.max_calls_per_minute = std::num::NonZeroU32::new(1);
    let (_dir, server) = authorized_as(Switches::default(), limited);
    let args = serde_json::json!({"symbol": "AAPL"});
    let _ = crate::testing::call_tool(&server, "get_quote", args.clone()).await;
    let second = crate::testing::call_tool(&server, "get_quote", args)
        .await
        .unwrap();
    assert_eq!(
        second.structured_content.unwrap()["error"]["code"],
        "rate_limited"
    );
}

/// An approved submission that fails before reaching the broker (here,
/// for want of a Schwab session) keeps its approval for the retry.
#[tokio::test]
async fn an_unsent_submission_gives_its_approval_back() {
    let (_dir, server) = authorized_as(
        Switches {
            trading: true,
            cancel: false,
        },
        policy(),
    );
    let args = serde_json::json!({"account_hash":"A","order":order("2".into())});
    let digest = intent_digest("place_order", &args);
    server
        .audit
        .approve(
            "desk",
            &digest,
            "operator",
            jiff::Timestamp::now().as_second() + 60,
        )
        .await
        .unwrap();
    for _ in 0..2 {
        let failed = crate::testing::call_tool(&server, "place_order", args.clone())
            .await
            .unwrap();
        assert_eq!(
            failed.structured_content.unwrap()["error"]["code"],
            "unavailable"
        );
        assert!(server.audit.is_approved("desk", &digest).await.unwrap());
    }
    assert_eq!(server.audit.records().await.unwrap().len(), 2);
}

/// A dispatch whose process died after the audit record but before the
/// venue journaled anything is settled from the venue's journal on the
/// next submission, its approval given back, instead of blocking the
/// principal until an operator steps in.
#[tokio::test]
async fn a_stranded_dispatch_is_settled_from_the_venue_journal() {
    let (_dir, server) = authorized_as(
        Switches {
            trading: true,
            cancel: false,
        },
        policy(),
    );
    let args = serde_json::json!({"account_hash":"A","order":order("2".into())});
    let digest = intent_digest("place_order", &args);
    server
        .audit
        .approve(
            "desk",
            &digest,
            "operator",
            jiff::Timestamp::now().as_second() + 600,
        )
        .await
        .unwrap();
    let stranded = server
        .audit
        .begin_once(
            "desk",
            "place_order",
            serde_json::json!({
                "principal": "desk",
                "intentDigest": digest,
                "requestId": "lost",
                "arguments": tag_intent(args.clone(), &digest),
            }),
            Some(digest.clone()),
        )
        .await
        .unwrap();
    // Too recent to judge: its dispatcher may still be running, and it
    // holds the one-use approval.
    let blocked = crate::testing::call_tool(&server, "place_order", args.clone())
        .await
        .unwrap();
    assert_eq!(
        blocked.structured_content.unwrap()["error"]["code"],
        "approval_required"
    );
    let id = stranded.clone();
    server
        .audit
        .database()
        .run(move |c| {
            c.execute(
                "UPDATE submissions SET created_at=created_at-180000 WHERE id=?1",
                [id],
            )
            .map_err(|e| rustyschwab::Error::Storage(e.to_string()))
        })
        .await
        .unwrap();
    let retried = crate::testing::call_tool(&server, "place_order", args.clone())
        .await
        .unwrap();
    // The retry itself reached the tool (and failed there, for want of
    // a Schwab session), so the stranded record no longer blocks it.
    assert_eq!(
        retried.structured_content.unwrap()["error"]["code"],
        "unavailable"
    );
    let settled = server.audit.record(&stranded).await.unwrap().unwrap();
    assert!(matches!(
        settled.outcome,
        Some(rustyschwab::execution::SubmissionOutcome::Reconciled { ref evidence })
            if evidence.contains("nothing reached the venue")
    ));
    assert!(server.audit.is_approved("desk", &digest).await.unwrap());
}

/// The digest and approval bind the model's arguments; only the
/// dispatched copy carries the derived tag, and an explicit tag stays.
#[tokio::test]
async fn submissions_are_tagged_with_their_intent_digest() {
    let (_dir, mut server) = authorized();
    let mut policy = policy();
    policy.require_approval = false;
    server.principal = Arc::new(policy);
    let args = serde_json::json!({"account_hash":"A","order":{"orderStrategyType":"SINGLE","orderType":"LIMIT","session":"NORMAL","duration":"DAY","price":"50","orderLegCollection":[{"quantity":"2","instruction":"BUY","instrument":{"symbol":"AAPL","assetType":"EQUITY"}}]}});
    let digest = intent_digest("place_order", &args);
    assert!(
        crate::testing::call_tool(&server, "place_order", args.clone())
            .await
            .unwrap()
            .is_error
    );
    let mut explicit = args.clone();
    explicit["order"]["tag"] = "desk-7".into();
    assert!(
        crate::testing::call_tool(&server, "place_order", explicit.clone())
            .await
            .unwrap()
            .is_error
    );
    let records = server.audit.records().await.unwrap();
    assert_eq!(records.len(), 2);
    let derived = format!("{INTENT_TAG_PREFIX}{}", &digest[..32]);
    let audited = |tag: &str| {
        &records
            .iter()
            .find(|r| r.request["arguments"]["order"]["tag"] == tag)
            .unwrap_or_else(|| panic!("no audit record tagged {tag}"))
            .request
    };
    assert_eq!(audited(&derived)["intentDigest"], digest);
    assert_eq!(
        audited("desk-7")["intentDigest"],
        intent_digest("place_order", &explicit)
    );
    assert_ne!(audited("desk-7")["intentDigest"], digest);

    let mut null_tag = args.clone();
    null_tag["order"]["tag"] = Value::Null;
    assert_eq!(tag_intent(null_tag, &digest)["order"]["tag"], derived);
    let not_an_order = serde_json::json!({"account_hash":"A","order":"?"});
    assert_eq!(tag_intent(not_an_order.clone(), &digest), not_an_order);
}
/// Prompts and resources follow the principal's tools and accounts: a
/// principal with `check_order` is offered both, rendered for the tools
/// and switches it has; one without sees neither, and the capabilities
/// its stdio dispatcher advertises agree.
#[tokio::test]
async fn guidance_is_gated_by_the_principal() {
    use crate::testing::{prompt_text, prompts, read_text, resources};
    let uri = guidance::ORDER_SPEC_URI;
    let prompt = guidance::PROPOSE_TRADE;
    let args = |account: &str| Some(serde_json::json!({"account_hash": account}));

    let (_dir, desk) = authorized();
    assert_eq!(resources(&desk).await.len(), 1);
    assert_eq!(prompts(&desk).await.len(), 1);
    assert!(desk.offers_guidance());
    assert!(
        read_text(&desk, uri)
            .await
            .unwrap()
            .starts_with("# OrderSpec")
    );
    assert!(read_text(&desk, "schwab://other").await.is_err());
    // Held `place_order`, but the trading switch is off.
    let text = prompt_text(&desk, prompt, args("A")).await.unwrap();
    assert!(text.contains("Call `get_account`"), "{text}");
    assert!(!text.contains("`get_quotes`"), "{text}");
    assert!(
        text.contains("does not submit orders (the operator's trading switch is off)"),
        "{text}"
    );
    // Another account, or a missing one, is refused before rendering.
    let denied = prompt_text(&desk, prompt, args("B")).await.unwrap_err();
    assert!(
        denied.to_string().contains("Account not authorized"),
        "{denied}"
    );
    assert!(prompt_text(&desk, prompt, None).await.is_err());
    assert!(prompt_text(&desk, "other", args("A")).await.is_err());

    // With the switch on, the same principal is walked through placing it.
    let (_dir, trading) = authorized_as(
        Switches {
            trading: true,
            cancel: true,
        },
        policy(),
    );
    let text = prompt_text(&trading, prompt, args("A")).await.unwrap();
    assert!(text.contains("call `place_order`"), "{text}");
    assert!(!text.contains("does not submit"), "{text}");

    // A reader holds no order tool: nothing is listed or served.
    let mut reader = policy();
    reader.tools = ["get_account", "get_quotes"].map(String::from).into();
    let (_dir, reader) = authorized_as(Switches::default(), reader);
    assert!(resources(&reader).await.is_empty());
    assert!(prompts(&reader).await.is_empty());
    assert!(!reader.offers_guidance());
    assert!(read_text(&reader, uri).await.is_err());
    assert!(prompt_text(&reader, prompt, args("A")).await.is_err());
}

/// Through the dispatcher a client talks to, a tool that exists but is
/// not granted is refused as `not_permitted` in the contract's shape,
/// and only the granted tools are listed.
#[tokio::test]
async fn ungranted_tools_are_refused_on_the_wire() {
    use tower::{Service, ServiceExt};
    let (_dir, server) = authorized();
    let mut dispatcher = server.dispatcher();
    let meta = serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let mut send = async |method: &str, params: Value| {
        let request = turbomcp::JsonRpcRequest::new(1, method, Some(params));
        let reply = dispatcher
            .ready()
            .await
            .unwrap()
            .call(request.into())
            .await
            .unwrap()
            .unwrap();
        let turbomcp::JsonRpcMessage::Response(reply) = reply else {
            panic!("expected a response");
        };
        reply.result.unwrap()
    };
    let refused = send(
        "tools/call",
        serde_json::json!({"name": "get_quotes", "arguments": {"symbols": ["AAPL"]},
                "_meta": meta}),
    )
    .await;
    assert_eq!(refused["isError"], true, "{refused}");
    assert_eq!(
        refused["structuredContent"]["error"]["code"], "not_permitted",
        "{refused}"
    );
    let listed = send("tools/list", serde_json::json!({"_meta": meta})).await;
    let names: Vec<&str> = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"get_account") && !names.contains(&"get_quotes"),
        "{names:?}"
    );

    // A tool the server does not have is a protocol error: invalid
    // params, as every revision lists an unknown tool.
    let unknown = serde_json::json!({"name": "no_such_tool", "arguments": {}, "_meta": meta});
    let request = turbomcp::JsonRpcRequest::new(2, "tools/call", Some(unknown));
    let reply = dispatcher
        .ready()
        .await
        .unwrap()
        .call(request.into())
        .await
        .unwrap();
    let Some(turbomcp::JsonRpcMessage::Response(reply)) = reply else {
        panic!("expected a response");
    };
    assert_eq!(reply.error.map(|e| e.code), Some(-32602));
}

#[tokio::test(start_paused = true)]
async fn detached_write_holds_dead_man_in_flight_guard_past_caller_timeout() {
    let (_dir, mut server) = writing_desk(Stalls {
        write: Duration::from_secs(30),
        ..Stalls::default()
    });
    server = server.with_dead_man_window(Duration::from_secs(60));
    let beacon = server.dead_man.clone().unwrap();
    let (late, took) = cancel(&server).await;
    assert_eq!(took, Duration::from_secs(10));
    assert_eq!(late["error"]["code"], "reconciliation_required", "{late}");
    // Caller returned on timeout, but detached write MUST keep beacon in_flight > 0.
    assert_eq!(beacon.status().seconds_left, 60);
    // Advance past the 30s detached write stall so it finishes and drops its guard.
    tokio::time::sleep(Duration::from_secs(30)).await;
    let records = server.audit.records().await.unwrap();
    assert!(records[0].outcome.is_some());
}
