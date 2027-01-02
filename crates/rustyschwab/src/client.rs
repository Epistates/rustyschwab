//! Main Schwab API client for REST endpoints.
//!
//! Provides authenticated access to accounts, trading, market data, and quotes.

use crate::auth::{AuthManager, create_bearer_header};
use crate::circuit_breaker::CircuitBreaker;
use crate::config::{ClientConfig, SchwabConfig};
use crate::error::{Error, Result};
use crate::request_budget::RequestBudget;
use crate::retry::RetryPolicy;
use crate::transport::HttpTransport;
use crate::types::accounts::{Account, AccountNumberHash, UserPreferences};
use crate::types::market_data::{
    ExpirationChainResponse, Instrument, InstrumentsResponse, Market, MarketsHoursResponse,
    MoverFrequency, MoverIndex, MoverSort, MoversResponse, OptionChainResponse,
    PriceHistoryResponse, Projection, QuoteField, QuoteItem, QuotesResponse,
};
use crate::types::trading::{
    Order, OrderRequest, OrderSubmitResponse, OrdersParams, Transaction, TransactionsParams,
};
use jiff::civil::Date;
use reqwest::{Method, StatusCode};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tracing::{debug, info};
use url::Url;
use urlencoding;

pub use crate::types::market_data::{OptionChainParams, PriceHistoryParams};

/// The least time a submission must have left on its deadline to be sent
/// (or half the timeout, if that is less). With less, it is refused unsent:
/// sending would likely end in `SubmissionUnknown` for an order that landed.
const MIN_SEND_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

/// `order` with the tag reconciliation finds it by: the caller's, or a new
/// `rs-<uuid>`.
fn tagged(order: &OrderRequest) -> OrderRequest {
    let mut tagged = order.clone();
    if tagged.tag.is_none() {
        tagged.tag = Some(format!("rs-{}", uuid::Uuid::new_v4()));
    }
    tagged
}

/// The error for a submission task that did not finish (a panic, or the
/// runtime shutting down). Once the intent is journaled (`attempt` is set)
/// the request may have left the process, so the outcome is unknown, never a
/// definite failure; reconciliation settles it. Before that, nothing was sent.
fn submission_task_failed(
    attempt: &std::sync::OnceLock<String>,
    cause: &dyn std::fmt::Display,
) -> Error {
    let error = Error::Storage(format!("Submission task failed: {cause}"));
    match attempt.get() {
        Some(attempt_id) => Error::SubmissionUnknown {
            attempt_id: attempt_id.clone(),
            source: Box::new(error),
        },
        None => error,
    }
}

/// A state write that follows work the operation has already done (the intent
/// journaled, the order possibly sent) failed because the state file stayed
/// busy. [`Error::StateBusy`] says that nothing was written and the same call
/// can be made again, which is true of the write but not of the operation, so
/// it is reported as it was before that kind existed: a storage failure the
/// caller reconciles, never a "busy, retry" answer for an order that may be
/// at the broker.
fn after_work(error: Error) -> Error {
    match error {
        Error::StateBusy(message) => Error::Storage(message),
        other => other,
    }
}

/// How the request pipeline treats an operation: whether a failure may be
/// sent again, which share of the request budget it draws on, and whether an
/// open circuit breaker refuses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpClass {
    /// Changes nothing at Schwab: retried within its deadline, refused by an
    /// open breaker.
    Read,
    /// A read the risk checks depend on (reconciliation, which keeps the
    /// risk baseline fresh, and the built-in provider's instrument-type
    /// lookup): as [`Read`](Self::Read), from the share of the budget reads
    /// cannot take.
    Recovery,
    /// Places or replaces an order: sent once under the execution lease and
    /// never retried; an ambiguous failure is `SubmissionUnknown`.
    Submission,
    /// Cancels an order: sent once, and let through an open breaker, since
    /// it only reduces risk.
    Cancel,
    /// Reads needed for protective controls (such as discovering working
    /// orders for a kill switch): retried within their deadline, let through
    /// an open breaker, and admitted from the critical budget share.
    ProtectiveRead,
}

/// An operation: the name that labels its metrics, spans and journal
/// records, and the [`OpClass`] that decides how it is sent. Each request
/// states both where it is made, so no name decides whether a write is
/// retried.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Op {
    name: &'static str,
    class: OpClass,
}

impl Op {
    pub(crate) const fn read(name: &'static str) -> Self {
        Self {
            name,
            class: OpClass::Read,
        }
    }
    pub(crate) const fn recovery(name: &'static str) -> Self {
        Self {
            name,
            class: OpClass::Recovery,
        }
    }
    pub(crate) const fn protective_read(name: &'static str) -> Self {
        Self {
            name,
            class: OpClass::ProtectiveRead,
        }
    }
    const fn submission(name: &'static str) -> Self {
        Self {
            name,
            class: OpClass::Submission,
        }
    }
    const fn cancel(name: &'static str) -> Self {
        Self {
            name,
            class: OpClass::Cancel,
        }
    }
}

/// One order placement or replacement, as the detached submission task
/// sends it.
struct Submission {
    op: Op,
    method: Method,
    path: String,
    account: String,
    /// The order a replacement replaces; `None` for a placement.
    replaces: Option<String>,
}

impl Submission {
    fn place(account: &str) -> Result<Self> {
        Ok(Self {
            op: Op::submission("place_order"),
            method: Method::POST,
            path: account_path(account, "/orders")?,
            account: account.to_owned(),
            replaces: None,
        })
    }
    fn replace(account: &str, order_id: &str) -> Result<Self> {
        Ok(Self {
            op: Op::submission("replace_order"),
            method: Method::PUT,
            path: order_path(account, order_id)?,
            account: account.to_owned(),
            replaces: Some(order_id.to_owned()),
        })
    }
}

#[derive(Clone)]
pub struct SchwabClient {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    mode_verified: tokio::sync::OnceCell<()>,
    journal: crate::execution::OrderJournal,
    execution: Arc<dyn crate::execution::ExecutionStore>,
    coordinator: Arc<dyn crate::coordination::Coordinator>,
    quota_key: String,
    risk: Option<Arc<dyn crate::risk::RiskProvider>>,
    submission_gate: parking_lot::RwLock<Option<String>>,
    draining: std::sync::atomic::AtomicBool,
    auth_manager: AuthManager,
    config: ClientConfig,
    transport: HttpTransport,
    rate_limiter: Option<Arc<RequestBudget>>,
    retry_policy: RetryPolicy,
    circuit_breaker: Arc<CircuitBreaker>,
    /// Wakes a [`RecoveryWorker`](crate::recovery::RecoveryWorker) early.
    reconciliation_wanted: Arc<tokio::sync::Notify>,
    /// Each account's net cash transfers for the trading day, as last read.
    pub(crate) day_transfers:
        parking_lot::Mutex<std::collections::HashMap<String, crate::reconciliation::DayTransfers>>,
}

impl std::fmt::Debug for SchwabClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchwabClient")
            .field("base_url", &self.inner.config.base_url)
            .field("journal", &self.inner.journal.path())
            .field("circuit", &self.inner.circuit_breaker.state())
            .field("submissions_suspended", &self.submissions_suspended())
            .finish_non_exhaustive()
    }
}

impl SchwabClient {
    /// Build a client. This opens the client's state database next to the
    /// token file, creating it the first time, so it does file I/O (blocking
    /// for a moment, longer on a slow disk) and reports an unusable state
    /// location as an error.
    pub fn new(config: SchwabConfig) -> Result<Self> {
        config.validate()?;

        let journal = crate::execution::OrderJournal::with_clock(
            config.oauth.tokens_file.with_extension("orders.json"),
            config.client.clock.clone(),
        );
        let origin = Url::parse(&config.client.base_url)
            .map_err(|e| Error::Config(format!("Invalid base URL: {e}")))?
            .origin()
            .ascii_serialization();
        let app_key_hash: String = Sha256::digest(config.oauth.app_key.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let budget_key = format!("{app_key_hash}:{origin}");
        let auth_manager = AuthManager::new(config.oauth).map_err(Error::Auth)?;
        let transport = HttpTransport::new(
            config.client.base_url.clone(),
            config.client.timeout,
            config.client.user_agent.clone(),
        )?;

        let rate_limiter = if config.client.rate_limit.enabled {
            Some(RequestBudget::shared(
                budget_key.clone(),
                &config.client.rate_limit,
            )?)
        } else {
            None
        };

        let retry_policy = RetryPolicy::new(&config.client.retry);
        let circuit_breaker = Arc::new(CircuitBreaker::new(config.client.circuit_breaker.clone()));

        // The state file is opened (and created, the first time) here, so a
        // problem with its location is reported by the constructor and no
        // request's deadline pays for creating it.
        journal.database().open()?;

        Ok(Self {
            inner: Arc::new(ClientInner {
                mode_verified: tokio::sync::OnceCell::new(),
                coordinator: Arc::new(journal.database().clone()),
                quota_key: budget_key.clone(),
                risk: None,
                submission_gate: parking_lot::RwLock::new(None),
                draining: std::sync::atomic::AtomicBool::new(false),
                execution: Arc::new(journal.clone()),
                journal,
                auth_manager,
                config: config.client,
                transport,
                rate_limiter,
                retry_policy,
                circuit_breaker,
                reconciliation_wanted: Arc::new(tokio::sync::Notify::new()),
                day_transfers: parking_lot::Mutex::new(std::collections::HashMap::new()),
            }),
        })
    }

    pub fn builder() -> SchwabClientBuilder {
        SchwabClientBuilder::new()
    }

    /// Configure a deployment-owned shared coordinator before cloning the client.
    /// Install a coherent set of remote enterprise services before cloning.
    pub fn with_enterprise_backends(
        mut self,
        execution: Arc<dyn crate::execution::ExecutionStore>,
        coordinator: Arc<dyn crate::coordination::Coordinator>,
        risk: Arc<dyn crate::risk::RiskProvider>,
    ) -> Result<Self> {
        let inner = Arc::get_mut(&mut self.inner)
            .ok_or_else(|| Error::Config("Configure enterprise services before cloning".into()))?;
        inner.execution = execution;
        inner.coordinator = coordinator;
        inner.risk = Some(risk);
        Ok(self)
    }
    /// Suspend new submissions while a required data source is recovering.
    /// Cancellations and reads remain available.
    pub fn suspend_submissions(&self, reason: &str) {
        *self.inner.submission_gate.write() = Some(reason.to_owned());
    }
    /// Trusted application recovery must establish readiness before clearing this gate.
    pub fn resume_submissions(&self) {
        *self.inner.submission_gate.write() = None;
    }
    /// Ask the recovery worker for a reconciliation pass now rather than at
    /// its next interval: account activity arrived, so orders or balances
    /// changed. Requests made during a pass start another one after it.
    pub fn request_reconciliation(&self) {
        self.inner.reconciliation_wanted.notify_one();
    }
    pub(crate) async fn reconciliation_requested(&self) {
        self.inner.reconciliation_wanted.notified().await
    }
    /// Permanently close submission admission on this client and all its clones.
    /// Reconciliation and cancellation remain available during process drain.
    pub fn begin_drain(&self) {
        self.inner
            .draining
            .store(true, std::sync::atomic::Ordering::Release);
    }
    pub fn submissions_suspended(&self) -> bool {
        self.inner
            .draining
            .load(std::sync::atomic::Ordering::Acquire)
            || self.inner.submission_gate.read().is_some()
    }
    /// Persist an operator halt shared by every client using this execution store.
    /// Recovery cannot clear it; in-flight broker writes still require reconciliation.
    pub async fn halt_submissions(&self, reason: &str, operator: &str) -> Result<()> {
        self.inner
            .execution
            .set_operator_halt(Some(reason.to_owned()), operator)
            .await
    }
    pub async fn clear_operator_halt(&self, operator: &str) -> Result<()> {
        self.inner.execution.set_operator_halt(None, operator).await
    }
    pub async fn operator_halt(&self) -> Result<Option<String>> {
        self.inner.execution.operator_halt().await
    }
    /// Local admission for a new submission: an operator halt or a
    /// data-recovery suspension refuses it before anything reaches the
    /// broker. Checked again on every attempt, so a pre-flight answer is
    /// advisory.
    pub async fn submission_admission(&self) -> Result<()> {
        if self.inner.execution.operator_halt().await?.is_some() {
            return Err(Error::Halted("Operator trading halt is active".into()));
        }
        if self.submissions_suspended() {
            return Err(Error::Suspended(
                "Required data recovery is incomplete, or the process is draining".into(),
            ));
        }
        Ok(())
    }
    pub fn execution_store(&self) -> Arc<dyn crate::execution::ExecutionStore> {
        self.inner.execution.clone()
    }
    pub fn with_coordinator(
        mut self,
        coordinator: Arc<dyn crate::coordination::Coordinator>,
    ) -> Result<Self> {
        Arc::get_mut(&mut self.inner)
            .ok_or_else(|| {
                Error::Config("Configure coordination before cloning the client".into())
            })?
            .coordinator = coordinator;
        Ok(self)
    }
    pub fn with_risk_provider(mut self, risk: Arc<dyn crate::risk::RiskProvider>) -> Result<Self> {
        Arc::get_mut(&mut self.inner)
            .ok_or_else(|| Error::Config("Configure risk before cloning the client".into()))?
            .risk = Some(risk);
        Ok(self)
    }
    pub(crate) fn day_transfers(
        &self,
    ) -> &parking_lot::Mutex<std::collections::HashMap<String, crate::reconciliation::DayTransfers>>
    {
        &self.inner.day_transfers
    }
    pub(crate) fn risk_provider(&self) -> Option<Arc<dyn crate::risk::RiskProvider>> {
        self.inner.risk.clone()
    }
    /// The clock this client and its state store judge by
    /// ([`ClientConfig::clock`]).
    pub(crate) fn clock(&self) -> &dyn crate::clock::Clock {
        &*self.inner.config.clock
    }
    pub fn circuit_state(&self) -> crate::circuit_breaker::CircuitState {
        self.inner.circuit_breaker.state()
    }
    /// This process's use of the credential's request budget, `None` when
    /// rate limiting is disabled.
    pub fn request_budget(&self) -> Option<crate::RequestBudgetUsage> {
        self.inner
            .rate_limiter
            .as_ref()
            .map(|budget| budget.usage())
    }
    pub fn coordinator(&self) -> Arc<dyn crate::coordination::Coordinator> {
        self.inner.coordinator.clone()
    }

    /// Check, once, that the state file belongs to a live client and not to
    /// a paper venue. The check runs on a task of its own, as a submission
    /// does: a caller that stops waiting (a deadline, a dropped future)
    /// abandons only its wait, and the next caller finds the check done, or
    /// waits for the one under way, instead of starting another behind the
    /// write the first one left running. A check that fails is made again by
    /// the next caller.
    async fn ensure_live_state(&self) -> Result<()> {
        if self.inner.mode_verified.initialized() {
            return Ok(());
        }
        let client = self.clone();
        tokio::spawn(async move { client.verify_live_state().await })
            .await
            .map_err(|e| Error::Storage(format!("Live state check failed: {e}")))?
    }
    async fn verify_live_state(&self) -> Result<()> {
        self.inner
            .mode_verified
            .get_or_try_init(|| async {
                self.inner
                    .journal
                    .database()
                    .write(|c| {
                        use crate::storage::{meta, sql};
                        let tx = c
                            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                            .map_err(sql)?;
                        let paper = meta::exists(&tx, "paper_config")?;
                        let mode = meta::get(&tx, "execution_mode")?;
                        if paper || mode.as_deref().is_some_and(|m| m != "live") {
                            return Err(Error::Config(
                                "Live client cannot use paper execution state".into(),
                            ));
                        }
                        meta::insert_if_new(&tx, "execution_mode", "live")?;
                        tx.commit().map_err(sql)
                    })
                    .await
            })
            .await
            .map(|_| ())
    }
    pub async fn init(&self) -> Result<()> {
        self.ensure_live_state().await?;
        self.inner.auth_manager.start().await.map_err(Error::Auth)?;
        info!("Schwab client initialized successfully");
        Ok(())
    }

    /// The execution journal this client records every order submission in.
    pub fn order_journal(&self) -> &crate::execution::OrderJournal {
        &self.inner.journal
    }

    /// Borrow the client's shared `AuthManager` (Arc-backed).
    ///
    /// Useful when building ancillary clients — e.g. a `StreamClient` — that
    /// need to reuse the same token refresh loop and on-disk token store.
    pub fn auth_manager(&self) -> AuthManager {
        self.inner.auth_manager.clone()
    }

    /// Borrow the HTTP client config (base URL, retry policy, etc.).
    pub fn client_config(&self) -> &ClientConfig {
        &self.inner.config
    }

    pub(crate) async fn request<T>(&self, op: Op, method: Method, path: &str) -> Result<T>
    where
        T: DeserializeOwned,
    {
        self.request_with_options::<T, ()>(op, method, path, None::<&()>, None::<&()>)
            .await
    }

    pub(crate) async fn request_with_query<T, Q>(
        &self,
        op: Op,
        method: Method,
        path: &str,
        query: &Q,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        Q: Serialize + ?Sized + Sync,
    {
        self.request_with_options(op, method, path, Some(query), None::<&()>)
            .await
    }

    pub(crate) async fn request_with_body<T, B>(
        &self,
        op: Op,
        method: Method,
        path: &str,
        body: &B,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        B: Serialize + Sync,
    {
        self.request_with_options::<T, ()>(op, method, path, None::<&()>, Some(body))
            .await
    }

    pub(crate) async fn request_with_options<T, Q>(
        &self,
        op: Op,
        method: Method,
        path: &str,
        query: Option<&Q>,
        body: Option<&(impl Serialize + ?Sized + Sync)>,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        Q: Serialize + ?Sized + Sync,
    {
        let method_label = method_label(&method);
        debug!(op = op.name, "Making API request");
        let method = &method;
        self.execute_resilient(op, method_label, None, None, move |token: String| {
            Box::pin(async move {
                let headers = vec![
                    ("Authorization".to_string(), create_bearer_header(&token)),
                    ("Accept".to_string(), "application/json".to_string()),
                ];
                self.inner
                    .transport
                    .request::<T>(method.clone(), path, headers, query, body)
                    .await
            })
        })
        .await
    }

    /// `GET` any Schwab REST path and return the raw JSON body.
    ///
    /// Escape hatch for endpoints without typed bindings and for shape
    /// conformance checks. The request goes through the same auth, request
    /// budget, circuit breaker and retry pipeline as the typed methods.
    /// Deliberately `GET`-only: writes must use the order methods so they
    /// are journaled and never replayed.
    ///
    /// `path` is relative to the configured base URL (for example
    /// `/marketdata/v1/quotes`); `query` pairs are URL-encoded for you.
    pub async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<serde_json::Value> {
        if !path.starts_with('/') {
            return Err(Error::InvalidParameter("path must start with '/'".into()));
        }
        self.request_with_options::<serde_json::Value, [(&str, &str)]>(
            Op::read("get_json"),
            Method::GET,
            path,
            (!query.is_empty()).then_some(query),
            None::<&()>,
        )
        .await
    }

    /// Submit an order (`POST`/`PUT`) whose success payload is the
    /// `Location` response header — Schwab returns 201 with an empty body
    /// for order placement/replacement, carrying the new order's URL in
    /// `Location`. See [`OrderSubmitResponse`].
    ///
    /// The submission runs on its own task. A caller that stops waiting (a
    /// dropped future, a client that went away, a deadline above this one)
    /// abandons only the answer: the journaled intent still reaches its
    /// outcome, rather than being left unresolved with the account blocked
    /// behind it.
    async fn submit_order_request(
        &self,
        submission: Submission,
        order: &OrderRequest,
        fence: Option<&crate::coordination::Lease>,
    ) -> Result<OrderSubmitResponse> {
        let client = self.clone();
        let order = order.clone();
        let fence = fence.cloned();
        // The task records its attempt id here as soon as the intent is
        // journaled, so a task that dies afterwards (a panic, or the runtime
        // shutting down) can still be reported against that attempt.
        let attempt = Arc::new(std::sync::OnceLock::<String>::new());
        let task_attempt = Arc::clone(&attempt);
        tokio::spawn(async move {
            client
                .submit_detached(&submission, &order, fence.as_ref(), &task_attempt)
                .await
        })
        .await
        .map_err(|e| submission_task_failed(&attempt, &e))?
    }

    async fn submit_detached(
        &self,
        submission: &Submission,
        order: &OrderRequest,
        fence: Option<&crate::coordination::Lease>,
        attempt: &std::sync::OnceLock<String>,
    ) -> Result<OrderSubmitResponse> {
        self.ensure_live_state().await?;
        self.submission_admission().await?;
        order.validate()?;
        let tagged_order = tagged(order);
        let order = &tagged_order;
        let Submission {
            op,
            method,
            path,
            account,
            replaces,
        } = submission;
        let (op, account, replaces) = (*op, account.as_str(), replaces.as_deref());
        if let Some(risk) = &self.inner.risk {
            // What the provider reads from the market it reads here, before
            // the intent is journaled: no account waits behind a pending
            // intent while it does, and an order it refuses leaves no trace.
            risk.screen(account, order, self).await?;
        }
        if let Some(order_id) = replaces {
            // Risk judges a replacement against the order it replaces, and
            // one this client has not reconciled yet has no exposure it can
            // judge: read it first. Nothing is recorded unless Schwab has
            // it, so a replacement of an unknown order is refused before
            // anything is sent and leaves no trace.
            let current = self.get_order(account, order_id).await?;
            self.inner
                .execution
                .record_order(account, serde_json::to_value(current)?)
                .await?;
        }
        let attempt_id = self
            .inner
            .execution
            .begin_once(account, op.name, serde_json::to_value(order)?, None)
            .await?;
        let _ = attempt.set(attempt_id.clone());
        let reserved = match (&self.inner.risk, replaces) {
            (None, _) => Ok(()),
            (Some(risk), None) => risk.reserve(account, &attempt_id, order).await,
            (Some(risk), Some(replaces)) => {
                risk.reserve_replacement(account, &attempt_id, order, replaces)
                    .await
            }
        };
        if let Err(error) = reserved {
            self.inner
                .execution
                .finish(&attempt_id, crate::execution::SubmissionOutcome::Rejected)
                .await
                .map_err(after_work)?;
            return Err(error);
        }
        let method_label = method_label(method);
        debug!(op = op.name, "Submitting order");
        let result = self
            .execute_resilient(
                op,
                method_label,
                Some((account, attempt_id.as_str(), order)),
                fence,
                move |token: String| {
                    Box::pin(async move {
                        let headers = vec![
                            ("Authorization".to_string(), create_bearer_header(&token)),
                            ("Accept".to_string(), "application/json".to_string()),
                        ];
                        self.inner
                            .transport
                            .request_for_location(method.clone(), path, headers, Some(order))
                            .await
                    })
                },
            )
            .await;

        let location = match result {
            Ok(location) => location,
            Err(Error::SubmissionUnknown { source, .. }) => {
                return Err(Error::SubmissionUnknown { attempt_id, source });
            }
            Err(error) => {
                // A definite rejection or failure before transmission resolves
                // the intent. Its risk is released whether or not recording
                // the rejection succeeded, since nothing reached the broker.
                // Either failure is the caller's to see, the recording one
                // first: a reservation left held counts against the caps
                // until an operator or reconciliation releases it.
                let finished = self
                    .inner
                    .execution
                    .finish(&attempt_id, crate::execution::SubmissionOutcome::Rejected)
                    .await
                    .map_err(after_work);
                let released = match &self.inner.risk {
                    Some(risk) => risk.release(&attempt_id).await.map_err(after_work),
                    None => Ok(()),
                };
                if let (Err(_), Err(release_error)) = (&finished, &released) {
                    tracing::warn!(
                        attempt_id = %attempt_id,
                        error = %release_error,
                        "Failed to release risk reservation after broker rejection"
                    );
                }
                finished?;
                released?;
                return Err(error);
            }
        };
        let order_id = location.as_deref().and_then(order_id_from_location);

        self.inner
            .execution
            .finish(
                &attempt_id,
                crate::execution::SubmissionOutcome::Accepted {
                    order_id: order_id.clone(),
                },
            )
            .await
            .map_err(|e| Error::SubmissionUnknown {
                attempt_id: attempt_id.clone(),
                source: Box::new(after_work(e)),
            })?;
        Ok(OrderSubmitResponse { order_id, location })
    }

    /// Run one logical API call through the full resilience stack:
    /// rate limiter → (token fetch → circuit breaker → retry policy) with a
    /// single refresh-and-retry on 401, recording request metrics either way.
    ///
    /// `call` receives the current access token and performs the actual
    /// transport request; it is re-invoked on each retry attempt. The
    /// future is boxed (`BoxFuture`) so its `Send` bound is explicit —
    /// opaque `AsyncFn` futures trip rustc's "implementation of `Send` is
    /// not general enough" limitation once embedded in spawned handlers.
    // The span carries the two static labels and nothing else: a path,
    // query, header or order would leave the process with the span when
    // `otel` export is on.
    #[tracing::instrument(
        name = "schwab.request",
        skip_all,
        fields(op = op.name, http.request.method = method_label)
    )]
    async fn execute_resilient<'a, T>(
        &'a self,
        op: Op,
        method_label: &'static str,
        risk_context: Option<(&str, &str, &OrderRequest)>,
        fence: Option<&crate::coordination::Lease>,
        call: impl Fn(String) -> futures_util::future::BoxFuture<'a, Result<T>> + 'a,
    ) -> Result<T> {
        self.ensure_live_state().await?;
        let start = std::time::Instant::now();
        let timeout = self.inner.config.timeout;
        let submission = op.class == OpClass::Submission;
        // Cancels and protective reads only ever serve risk reduction: they
        // must not be refused because read traffic tripped the breaker.
        // Cancels are never retried, since a retry after a cancel that landed
        // answers 4xx and hides it; protective reads are safe GETs and retry.
        let protective = matches!(op.class, OpClass::Cancel | OpClass::ProtectiveRead);
        // Writes and the reconciliation that keeps the risk baseline fresh
        // keep a share of the request budget reads cannot take.
        let priority = match op.class {
            OpClass::Submission | OpClass::Cancel | OpClass::ProtectiveRead => {
                crate::request_budget::Priority::Critical
            }
            OpClass::Recovery => crate::request_budget::Priority::Recovery,
            OpClass::Read => crate::request_budget::Priority::Normal,
        };
        let attempt_id = submission.then(|| uuid::Uuid::new_v4().to_string());
        let sent = std::sync::atomic::AtomicBool::new(false);
        let in_flight = std::sync::atomic::AtomicBool::new(false);
        let breaker_generation = std::sync::atomic::AtomicU64::new(0);
        let result = async {
            // The first token is fetched before acquiring the execution lease
            // and outside the request deadline: a refresh has its own timeouts
            // and must not hold the lease while refreshing.
            let first_token = self
                .inner
                .auth_manager
                .get_access_token()
                .await
                .map_err(Error::Auth)?;
            // Submissions sharing the credential take turns. The wait has its
            // own bound, and the deadline starts once this one's turn comes:
            // a queue must not eat the time a submission has to be answered.
            let mut ownership = if submission {
                Some(
                    crate::coordination::LeaseSession::acquire_waiting(
                        self.inner.coordinator.clone(),
                        &format!("execution:{}", self.inner.quota_key),
                        timeout,
                    )
                    .await?,
                )
            } else {
                None
            };
            let deadline = tokio::time::Instant::now() + timeout;
            // The error of the last attempt that finished, kept for the
            // timeout if the deadline falls while the next one is in flight.
            let last_failure = parking_lot::Mutex::new(None);
            let operation = async {
                let mut first_token = Some(first_token);
                let mut refreshed = false;
                loop {
                    let token = match first_token.take() {
                        Some(token) => token,
                        None => self
                            .inner
                            .auth_manager
                            .get_access_token()
                            .await
                            .map_err(Error::Auth)?,
                    };
                    let attempt = || async {
                        if let Some(budget) = &self.inner.rate_limiter {
                            budget
                                .admit(self.inner.coordinator.as_ref(), priority)
                                .await?;
                        }
                        if submission {
                            self.submission_admission().await?;
                        }
                        if let Some((account, attempt, order)) = risk_context {
                            if let Some(risk) = &self.inner.risk {
                                if let Some(lease) = fence {
                                    risk.revalidate_fenced(account, attempt, order, lease)
                                        .await?;
                                } else {
                                    risk.revalidate(account, attempt, order).await?;
                                }
                            } else if let Some(lease) = fence
                                && !self.inner.coordinator.valid(lease).await?
                            {
                                return Err(Error::OwnershipLost);
                            }
                            // Too little time left to hear the answer: refuse
                            // unsent rather than risk an unknown outcome.
                            if deadline.saturating_duration_since(tokio::time::Instant::now())
                                < MIN_SEND_WINDOW.min(timeout / 2)
                            {
                                return Err(Error::timeout(timeout.as_secs()));
                            }
                            // Last step before the request leaves: from here
                            // on the intent may have reached the broker.
                            self.inner.execution.arm(attempt).await?;
                        }
                        sent.store(true, std::sync::atomic::Ordering::Relaxed);
                        in_flight.store(true, std::sync::atomic::Ordering::Relaxed);
                        let outcome = call(token.clone()).await;
                        in_flight.store(false, std::sync::atomic::Ordering::Relaxed);
                        outcome
                    };
                    let result = if op.class == OpClass::Cancel {
                        attempt().await
                    } else if op.class == OpClass::ProtectiveRead {
                        self.inner
                            .retry_policy
                            .execute_until_recording(Some(deadline), &last_failure, attempt)
                            .await
                    } else {
                        self.inner
                            .circuit_breaker
                            .call_with_generation(&breaker_generation, || async {
                                if submission {
                                    attempt().await
                                } else {
                                    self.inner
                                        .retry_policy
                                        .execute_until_recording(
                                            Some(deadline),
                                            &last_failure,
                                            attempt,
                                        )
                                        .await
                                }
                            })
                            .await
                    };
                    // A write never replays, even on 401. Caller can reconcile and
                    // explicitly submit a new intent after credentials recover.
                    if !submission
                        && result
                            .as_ref()
                            .err()
                            .is_some_and(|e| e.http_status() == Some(StatusCode::UNAUTHORIZED))
                        && !refreshed
                    {
                        let auth = self.inner.auth_manager.clone();
                        let rejected = token.clone();
                        tokio::spawn(async move { auth.refresh_rejected_token(&rejected).await })
                            .await
                            .map_err(|e| {
                                Error::Auth(crate::error::AuthError::RefreshFailed(format!(
                                    "token refresh task failed: {e}"
                                )))
                            })?
                            .map_err(Error::Auth)?;
                        refreshed = true;
                        *last_failure.lock() = result.err();
                        continue;
                    }
                    return result;
                }
            };
            let timed = async {
                tokio::time::timeout_at(deadline, operation)
                    .await
                    .unwrap_or_else(|_| {
                        // Only a request actually in flight when the deadline
                        // fell went unanswered: a dropped 429/backoff wait
                        // must not trip the circuit breaker.
                        if in_flight.load(std::sync::atomic::Ordering::Relaxed) && !protective {
                            self.inner.circuit_breaker.record_unanswered(
                                breaker_generation.load(std::sync::atomic::Ordering::Relaxed),
                            );
                        }
                        Err(Error::Timeout {
                            duration: timeout.as_secs(),
                            source: last_failure.lock().take().map(Box::new),
                        })
                    })
            };
            // The lease is released after the deadline's verdict, outside it,
            // so an answer that arrived is never discarded while it is.
            match ownership.as_mut() {
                Some(ownership) => ownership.run(timed).await,
                None => timed.await,
            }
        }
        .await;
        let result = result.map_err(|e| {
            let definite_non_acceptance = matches!(
                e.http_status(),
                Some(
                    StatusCode::BAD_REQUEST
                        | StatusCode::UNAUTHORIZED
                        | StatusCode::FORBIDDEN
                        | StatusCode::NOT_FOUND
                        | StatusCode::METHOD_NOT_ALLOWED
                        | StatusCode::UNPROCESSABLE_ENTITY
                        | StatusCode::TOO_MANY_REQUESTS
                )
            ) || matches!(e, Error::RateLimit { .. });
            let ambiguous = sent.load(std::sync::atomic::Ordering::Relaxed)
                && (matches!(e, Error::OwnershipLost)
                    || matches!(e.http_status(), Some(StatusCode::REQUEST_TIMEOUT))
                    || (e.http_status().is_some() && !definite_non_acceptance)
                    || (e.is_retryable() && !matches!(e, Error::RateLimit { .. })));
            if submission && ambiguous {
                metrics::counter!(crate::metrics::SUBMISSION_UNKNOWN_TOTAL).increment(1);
                Error::SubmissionUnknown {
                    attempt_id: attempt_id.unwrap_or_default(),
                    source: Box::new(e),
                }
            } else {
                e
            }
        });
        let status = match &result {
            Ok(_) => "2xx",
            Err(e) => e
                .http_status()
                .map(|s| crate::metrics::status_class(s.as_u16()))
                .unwrap_or("error"),
        };
        metrics::counter!(
            crate::metrics::HTTP_REQUESTS_TOTAL,
            "op" => op.name,
            "method" => method_label,
            "status" => status
        )
        .increment(1);
        metrics::histogram!(
            crate::metrics::HTTP_REQUEST_DURATION,
            "op" => op.name,
            "method" => method_label
        )
        .record(start.elapsed().as_secs_f64());
        result
    }

    // ==================== Market Data Endpoints ====================

    /// Get quotes for multiple symbols
    pub async fn get_quotes(&self, symbols: &[&str]) -> Result<QuotesResponse> {
        self.get_quotes_with_options(symbols, &[], None).await
    }

    /// Get quotes for multiple symbols with advanced options.
    ///
    /// An empty `fields` slice leaves the parameter off, which Schwab
    /// treats as [`QuoteField::All`].
    pub async fn get_quotes_with_options(
        &self,
        symbols: &[&str],
        fields: &[QuoteField],
        indicative: Option<bool>,
    ) -> Result<QuotesResponse> {
        self.quotes(
            Op::read("get_quotes_with_options"),
            symbols,
            fields,
            indicative,
        )
        .await
    }

    /// The quote the built-in risk provider reads a symbol's instrument
    /// type from: as [`get_quotes`](Self::get_quotes) for that one symbol,
    /// but from the share of the request budget reads cannot take, so other
    /// reads cannot hold up an order behind it.
    pub(crate) async fn risk_quote(&self, symbol: &str) -> Result<QuotesResponse> {
        self.quotes(Op::recovery("risk_instrument_type"), &[symbol], &[], None)
            .await
    }

    /// `GET /quotes` for `symbols`, sent as `op`.
    async fn quotes(
        &self,
        op: Op,
        symbols: &[&str],
        fields: &[QuoteField],
        indicative: Option<bool>,
    ) -> Result<QuotesResponse> {
        if symbols.is_empty() {
            return Err(Error::InvalidParameter("No symbols provided".to_string()));
        }
        if let Some(symbol) = symbols
            .iter()
            .find(|s| s.trim().is_empty() || s.contains(','))
        {
            return Err(Error::InvalidParameter(format!(
                "Invalid symbol {symbol:?} in request"
            )));
        }
        let mut params = vec![("symbols", symbols.join(","))];
        if let Some(fields) = quote_fields_csv(fields) {
            params.push(("fields", fields));
        }
        if let Some(i) = indicative {
            params.push(("indicative", i.to_string()));
        }
        self.request_with_query(op, Method::GET, "/marketdata/v1/quotes", &params)
            .await
    }

    /// Get quote for a single symbol.
    ///
    /// Like `/quotes`, the single-symbol endpoint returns a response keyed
    /// by symbol — `{"AAPL": {...}}` — so we fetch the map and extract the
    /// requested entry.
    pub async fn get_quote(&self, symbol: &str) -> Result<QuoteItem> {
        self.get_quote_with_options(symbol, &[]).await
    }

    /// Get quote for a single symbol with advanced options.
    ///
    /// An empty `fields` slice leaves the parameter off, which Schwab
    /// treats as [`QuoteField::All`].
    pub async fn get_quote_with_options(
        &self,
        symbol: &str,
        fields: &[QuoteField],
    ) -> Result<QuoteItem> {
        validate_market_path_param("symbol", symbol)?;
        let mut params = Vec::new();
        if let Some(fields) = quote_fields_csv(fields) {
            params.push(("fields", fields));
        }
        let encoded_symbol = urlencoding::encode(symbol);
        let mut response: QuotesResponse = self
            .request_with_query(
                Op::read("get_quote_with_options"),
                Method::GET,
                &format!("/marketdata/v1/{}/quotes", encoded_symbol),
                &params,
            )
            .await?;

        // The requested symbol should be the exact key; allow the sole
        // entry only when Schwab normalized a single-symbol response key.
        if let Some(item) = response.quotes.remove(symbol) {
            return Ok(item);
        }
        if response.quotes.len() == 1
            && let Some(item) = response.quotes.into_values().next()
        {
            return Ok(item);
        }
        Err(Error::Api {
            code: "NOT_FOUND".to_string(),
            message: format!("no quote returned for symbol {symbol}"),
        })
    }

    /// Get price history for a symbol.
    ///
    /// Rejects period/frequency combinations Schwab does not accept before
    /// the request is sent; see [`PriceHistoryParams::validate`].
    pub async fn get_price_history(
        &self,
        params: &PriceHistoryParams,
    ) -> Result<PriceHistoryResponse> {
        params.validate()?;
        self.request_with_query(
            Op::read("get_price_history"),
            Method::GET,
            "/marketdata/v1/pricehistory",
            params,
        )
        .await
    }

    /// Get option chain for a symbol.
    ///
    /// Rejects out-of-range parameters before the request is sent; see
    /// [`OptionChainParams::validate`].
    pub async fn get_option_chain(
        &self,
        params: &OptionChainParams,
    ) -> Result<OptionChainResponse> {
        params.validate()?;
        self.request_with_query(
            Op::read("get_option_chain"),
            Method::GET,
            "/marketdata/v1/chains",
            params,
        )
        .await
    }

    /// Get option expiration dates for a symbol
    pub async fn get_option_expiration_chain(
        &self,
        symbol: &str,
    ) -> Result<ExpirationChainResponse> {
        if symbol.trim().is_empty() {
            return Err(Error::InvalidParameter("symbol is required".into()));
        }
        let params = [("symbol", symbol)];
        self.request_with_query(
            Op::read("get_option_expiration_chain"),
            Method::GET,
            "/marketdata/v1/expirationchain",
            &params,
        )
        .await
    }

    /// Get market movers for an index or screener universe.
    pub async fn get_movers(
        &self,
        index: MoverIndex,
        sort: Option<MoverSort>,
        frequency: Option<MoverFrequency>,
    ) -> Result<MoversResponse> {
        let mut params = Vec::new();
        if let Some(sort) = sort {
            params.push(("sort", sort.as_str().to_owned()));
        }
        if let Some(frequency) = frequency {
            params.push(("frequency", frequency.as_minutes().to_string()));
        }

        let encoded_index = urlencoding::encode(index.as_str());
        self.request_with_query(
            Op::read("get_movers"),
            Method::GET,
            &format!("/marketdata/v1/movers/{}", encoded_index),
            &params,
        )
        .await
    }

    /// Search for instruments
    pub async fn search_instruments(
        &self,
        symbol: &str,
        projection: Projection,
    ) -> Result<InstrumentsResponse> {
        if symbol.trim().is_empty() {
            return Err(Error::InvalidParameter("symbol is required".into()));
        }
        let params = [("symbol", symbol), ("projection", projection.as_str())];
        self.request_with_query(
            Op::read("search_instruments"),
            Method::GET,
            "/marketdata/v1/instruments",
            &params,
        )
        .await
    }

    /// Get instrument details by CUSIP
    pub async fn get_instrument(&self, cusip: &str) -> Result<Instrument> {
        validate_market_path_param("cusip", cusip)?;
        let encoded_cusip = urlencoding::encode(cusip);
        let response: InstrumentsResponse = self
            .request(
                Op::read("get_instrument"),
                Method::GET,
                &format!("/marketdata/v1/instruments/{}", encoded_cusip),
            )
            .await?;
        response
            .instruments
            .into_iter()
            .next()
            .ok_or_else(|| Error::Api {
                code: "NOT_FOUND".into(),
                message: "No instrument returned".into(),
            })
    }

    /// Get market hours for multiple markets.
    ///
    /// Schwab nests the response two levels deep — market type to product
    /// code to hours: `{"equity": {"EQ": {...}}}`.
    pub async fn get_markets(
        &self,
        markets: &[Market],
        date: Option<Date>,
    ) -> Result<MarketsHoursResponse> {
        if markets.is_empty() {
            return Err(Error::InvalidParameter("No markets provided".into()));
        }
        let markets = markets
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let mut params = vec![("markets", markets)];
        if let Some(date) = date {
            params.push(("date", date.to_string()));
        }
        self.request_with_query(
            Op::read("get_markets"),
            Method::GET,
            "/marketdata/v1/markets",
            &params,
        )
        .await
    }

    /// Get market hours for a single market.
    ///
    /// The Schwab `/markets/{marketId}` endpoint returns the same nested
    /// shape as `/markets` — market type to product code to hours — with
    /// just the requested market populated.
    pub async fn get_market(
        &self,
        market: Market,
        date: Option<Date>,
    ) -> Result<MarketsHoursResponse> {
        let mut params = Vec::new();
        if let Some(date) = date {
            params.push(("date", date.to_string()));
        }
        self.request_with_query(
            Op::read("get_market"),
            Method::GET,
            &format!("/marketdata/v1/markets/{}", market.as_str()),
            &params,
        )
        .await
    }

    // ==================== Account & Trading Endpoints ====================

    /// Get all linked account numbers
    pub async fn get_account_numbers(&self) -> Result<Vec<AccountNumberHash>> {
        self.request(
            Op::read("get_account_numbers"),
            Method::GET,
            "/trader/v1/accounts/accountNumbers",
        )
        .await
    }

    /// Get all account details
    pub async fn get_accounts(&self, include_positions: bool) -> Result<Vec<Account>> {
        let params = if include_positions {
            vec![("fields", "positions")]
        } else {
            vec![]
        };
        self.request_with_query(
            Op::read("get_accounts"),
            Method::GET,
            "/trader/v1/accounts",
            &params,
        )
        .await
    }

    /// Get specific account details
    pub async fn get_account(
        &self,
        account_hash: &str,
        include_positions: bool,
    ) -> Result<Account> {
        let params = if include_positions {
            vec![("fields", "positions")]
        } else {
            vec![]
        };
        self.request_with_query(
            Op::read("get_account"),
            Method::GET,
            &account_path(account_hash, "")?,
            &params,
        )
        .await
    }

    /// Get orders for an account.
    ///
    /// Rejects an inverted window or a zero page size before the request is
    /// sent; see [`OrdersParams::validate`].
    pub async fn get_account_orders(
        &self,
        account_hash: &str,
        params: &OrdersParams,
    ) -> Result<Vec<Order>> {
        params.validate()?;
        self.request_with_query(
            Op::read("get_account_orders"),
            Method::GET,
            &account_path(account_hash, "/orders")?,
            params,
        )
        .await
    }

    /// Place an order.
    ///
    /// On success Schwab returns 201 with an empty body; the new order's ID
    /// comes back in the `Location` header (see [`OrderSubmitResponse`]).
    pub async fn place_order(
        &self,
        account_hash: &str,
        order: &OrderRequest,
    ) -> Result<OrderSubmitResponse> {
        self.submit_order_request(Submission::place(account_hash)?, order, None)
            .await
    }

    /// Dispatch through a gateway-owned lease, checked after queue/auth waits.
    pub async fn place_order_fenced(
        &self,
        account: &str,
        order: &OrderRequest,
        lease: &crate::coordination::Lease,
    ) -> Result<OrderSubmitResponse> {
        self.submit_order_request(Submission::place(account)?, order, Some(lease))
            .await
    }
    pub async fn replace_order_fenced(
        &self,
        account: &str,
        id: &str,
        order: &OrderRequest,
        lease: &crate::coordination::Lease,
    ) -> Result<OrderSubmitResponse> {
        self.submit_order_request(Submission::replace(account, id)?, order, Some(lease))
            .await
    }

    /// Get a specific order
    pub async fn get_order(&self, account_hash: &str, order_id: &str) -> Result<Order> {
        self.request(
            Op::read("get_order"),
            Method::GET,
            &order_path(account_hash, order_id)?,
        )
        .await
    }

    /// Cancel an order.
    ///
    /// Unlike placement, a cancellation creates no exposure, so it is allowed
    /// while submissions are halted, passes an open circuit breaker, and
    /// opens no intent in the execution journal. It is sent once and not
    /// retried: a retry after a cancel that landed answers 4xx and hides it.
    /// Only a 401 is answered with one token refresh and one more send.
    /// Record who cancelled what in the calling layer: the MCP server and the
    /// authority audit every cancellation per principal.
    pub async fn cancel_order(&self, account_hash: &str, order_id: &str) -> Result<()> {
        self.request(
            Op::cancel("cancel_order"),
            Method::DELETE,
            &order_path(account_hash, order_id)?,
        )
        .await
    }

    /// Replace an order.
    ///
    /// Schwab atomically cancels the old order and creates a new one; like
    /// [`place_order`](Self::place_order), the new order's ID is returned
    /// via the `Location` header.
    pub async fn replace_order(
        &self,
        account_hash: &str,
        order_id: &str,
        order: &OrderRequest,
    ) -> Result<OrderSubmitResponse> {
        self.submit_order_request(Submission::replace(account_hash, order_id)?, order, None)
            .await
    }

    /// Preview an order without submitting it: Schwab's validation
    /// findings, projected balances and fees.
    ///
    /// A preview Schwab would refuse still succeeds here; check
    /// [`OrderPreview::is_rejected`](crate::types::trading::OrderPreview::is_rejected).
    /// The order is tagged as [`place_order`](Self::place_order) would tag
    /// it, so the preview judges what placement sends.
    pub async fn preview_order(
        &self,
        account_hash: &str,
        order: &OrderRequest,
    ) -> Result<crate::types::trading::OrderPreview> {
        order.validate()?;
        self.request_with_body(
            Op::read("preview_order"),
            Method::POST,
            &account_path(account_hash, "/previewOrder")?,
            &tagged(order),
        )
        .await
    }

    /// Get all orders across all accounts.
    ///
    /// Rejects an inverted window or a zero page size before the request is
    /// sent; see [`OrdersParams::validate`].
    pub async fn get_all_orders(&self, params: &OrdersParams) -> Result<Vec<Order>> {
        params.validate()?;
        self.request_with_query(
            Op::read("get_all_orders"),
            Method::GET,
            "/trader/v1/orders",
            params,
        )
        .await
    }

    /// Get account transactions.
    ///
    /// Rejects an inverted window or an empty type list before the request
    /// is sent; see [`TransactionsParams::validate`].
    pub async fn get_transactions(
        &self,
        account_hash: &str,
        params: &TransactionsParams,
    ) -> Result<Vec<Transaction>> {
        self.get_transactions_op(Op::read("get_transactions"), account_hash, params)
            .await
    }

    pub(crate) async fn get_transactions_for_recovery(
        &self,
        account_hash: &str,
        params: &TransactionsParams,
    ) -> Result<Vec<Transaction>> {
        self.get_transactions_op(Op::recovery("reconcile_transfers"), account_hash, params)
            .await
    }

    async fn get_transactions_op(
        &self,
        op: Op,
        account_hash: &str,
        params: &TransactionsParams,
    ) -> Result<Vec<Transaction>> {
        params.validate()?;
        let path = account_path(account_hash, "/transactions")?;
        if params.types.len() <= 1 {
            return self
                .request_with_query(op, Method::GET, &path, params)
                .await;
        }
        // Schwab documents `types` as a single value per request; issue one
        // request per type and merge/deduplicate by `activity_id`.
        let mut merged = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for kind in &params.types {
            let single = TransactionsParams {
                types: vec![*kind],
                ..params.clone()
            };
            let batch: Vec<Transaction> = self
                .request_with_query(op, Method::GET, &path, &single)
                .await?;
            for transaction in batch {
                if let Some(id) = transaction.activity_id
                    && !seen.insert(id)
                {
                    continue;
                }
                merged.push(transaction);
            }
        }
        Ok(merged)
    }

    /// Get a specific transaction
    pub async fn get_transaction(
        &self,
        account_hash: &str,
        transaction_id: &str,
    ) -> Result<Transaction> {
        path_segment("transaction_id", transaction_id)?;
        self.request(
            Op::read("get_transaction"),
            Method::GET,
            &account_path(account_hash, &format!("/transactions/{transaction_id}"))?,
        )
        .await
    }

    /// Get user preferences
    pub async fn get_user_preferences(&self) -> Result<UserPreferences> {
        self.request(
            Op::read("get_user_preferences"),
            Method::GET,
            "/trader/v1/userPreference",
        )
        .await
    }
}

/// Comma-separated `fields` value, or `None` when the caller wants Schwab's
/// default (every section).
fn quote_fields_csv(fields: &[QuoteField]) -> Option<String> {
    if fields.is_empty() {
        return None;
    }
    Some(
        fields
            .iter()
            .map(|f| f.as_str())
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// Reject path-segment traversal (`.`, `..`) and control characters in URL
/// market-data identifiers while still preserving valid tickers (`$SPX`,
/// `BRK/B`, OSI option symbols) that `urlencoding::encode` handles.
fn validate_market_path_param(name: &str, value: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidParameter(format!("{name} is required")));
    }
    if trimmed == "." || trimmed == ".." || value.chars().any(char::is_control) {
        return Err(Error::InvalidParameter(format!(
            "{name} contains characters that are not valid in a market identifier"
        )));
    }
    Ok(())
}

/// Reject values that cannot be a Schwab identifier before they reach a
/// URL path. Schwab identifiers are URL-safe (`[A-Za-z0-9_-]`), so anything
/// else is a caller bug that would otherwise surface as an opaque 4xx or,
/// for an embedded `/`, as a request for a different resource.
pub(crate) fn path_segment(name: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::InvalidParameter(format!("{name} must not be empty")));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::InvalidParameter(format!(
            "{name} contains characters that are not valid in a Schwab identifier"
        )));
    }
    Ok(())
}

/// Build a `/trader/v1/accounts/{account_hash}{suffix}` path.
///
/// Besides the [`path_segment`] rules, an all-digit value is refused: that
/// is an account *number*, and Schwab expects the opaque `hashValue` from
/// `get_account_numbers` here.
pub(crate) fn account_path(account_hash: &str, suffix: &str) -> Result<String> {
    path_segment("account_hash", account_hash)?;
    if account_hash.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::InvalidParameter(
            "account_hash looks like an account number; use the hashValue from get_account_numbers"
                .into(),
        ));
    }
    Ok(format!("/trader/v1/accounts/{account_hash}{suffix}"))
}

/// Build a `/trader/v1/accounts/{account_hash}/orders/{order_id}` path.
/// `order_id` must be a broker order ID
/// ([`is_broker_order_id`](crate::execution::is_broker_order_id)).
pub(crate) fn order_path(account_hash: &str, order_id: &str) -> Result<String> {
    if !crate::execution::is_broker_order_id(order_id) {
        return Err(Error::InvalidParameter(
            "order_id must be a Schwab order ID: a whole number in plain digits".into(),
        ));
    }
    account_path(account_hash, &format!("/orders/{order_id}"))
}

/// The order ID a `Location` header value names: the last non-empty path
/// segment of the order resource URL, when it is a broker order ID
/// ([`is_broker_order_id`](crate::execution::is_broker_order_id)).
fn order_id_from_location(location: &str) -> Option<String> {
    let path = location.split(['?', '#']).next()?.trim();
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .map(str::trim)
        .filter(|s| crate::execution::is_broker_order_id(s))
        .map(str::to_string)
}

/// Static label for the request method, used in metrics.
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::PATCH => "PATCH",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        _ => "OTHER",
    }
}

#[derive(Debug, Clone)]
#[must_use = "a builder does nothing until `build` is called"]
pub struct SchwabClientBuilder {
    config: Option<SchwabConfig>,
}

impl SchwabClientBuilder {
    pub fn new() -> Self {
        Self { config: None }
    }

    pub fn config(mut self, config: SchwabConfig) -> Self {
        self.config = Some(config);
        self
    }

    pub fn build(self) -> Result<SchwabClient> {
        let config = match self.config {
            Some(config) => config,
            None => {
                let has_env_config =
                    std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("SCHWAB_"));
                if !has_env_config {
                    return Err(Error::Config("No configuration provided".to_string()));
                }
                SchwabConfig::from_env()?
            }
        };

        SchwabClient::new(config)
    }
}

impl Default for SchwabClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_submission_task_lost_after_journaling_is_unknown_not_failed() {
        let attempt = std::sync::OnceLock::new();
        // Before the intent exists nothing could have been sent.
        assert!(matches!(
            submission_task_failed(&attempt, &"panicked"),
            Error::Storage(_)
        ));
        attempt.set("attempt-1".to_owned()).unwrap();
        let Error::SubmissionUnknown { attempt_id, source } =
            submission_task_failed(&attempt, &"panicked")
        else {
            panic!("a journaled submission must report SubmissionUnknown");
        };
        assert_eq!(attempt_id, "attempt-1");
        assert!(source.to_string().contains("panicked"));
    }

    #[test]
    fn account_path_accepts_hashes_and_rejects_numbers_and_separators() {
        assert_eq!(
            account_path("A1B2-c3_D4", "/orders").unwrap(),
            "/trader/v1/accounts/A1B2-c3_D4/orders"
        );
        for bad in ["", "12345678", "abc/def", "abc?x=1", "a b", "héllo"] {
            let err = account_path(bad, "").unwrap_err();
            assert!(
                matches!(err, Error::InvalidParameter(_)),
                "{bad:?} produced {err:?}"
            );
        }
        assert!(
            account_path("12345678", "")
                .unwrap_err()
                .to_string()
                .contains("account number")
        );
    }

    #[test]
    fn order_path_validates_both_segments() {
        assert_eq!(
            order_path("hash", "123456").unwrap(),
            "/trader/v1/accounts/hash/orders/123456"
        );
        for not_an_order_id in ["", "1/2", "abc", "-5", "7.0"] {
            assert!(
                order_path("hash", not_an_order_id).is_err(),
                "{not_an_order_id:?}"
            );
        }
        assert!(order_path("", "1").is_err());
    }

    #[test]
    fn market_path_param_rejects_traversal_and_keeps_valid_symbols() {
        for ok in [
            "AAPL",
            "$SPX",
            "BRK/B",
            "AAPL  240517P00190000",
            "037833100",
        ] {
            assert!(validate_market_path_param("symbol", ok).is_ok(), "{ok}");
        }
        for bad in ["", "   ", ".", "..", " .. ", "AAPL\n"] {
            assert!(
                validate_market_path_param("symbol", bad).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn quote_fields_csv_omits_empty_and_joins_wire_names() {
        assert_eq!(quote_fields_csv(&[]), None);
        assert_eq!(
            quote_fields_csv(&[QuoteField::Quote, QuoteField::Fundamental]).as_deref(),
            Some("quote,fundamental")
        );
    }

    #[test]
    fn order_id_from_location_parses_last_segment() {
        assert_eq!(
            super::order_id_from_location(
                "https://api.schwabapi.com/trader/v1/accounts/ABC123/orders/456789"
            ),
            Some("456789".to_string())
        );
        assert_eq!(
            super::order_id_from_location(
                "https://api.schwabapi.com/trader/v1/accounts/ABC123/orders/456789/"
            ),
            Some("456789".to_string())
        );
        assert_eq!(
            super::order_id_from_location(
                "  https://api.schwabapi.com/trader/v1/accounts/ABC123/orders/456789/?foo=bar#frag  "
            ),
            Some("456789".to_string())
        );
        assert_eq!(
            super::order_id_from_location(
                "https://api.schwabapi.com/trader/v1/accounts/ABC123/orders/456789#frag"
            ),
            Some("456789".to_string())
        );
        assert_eq!(super::order_id_from_location(""), None);
        let max = u64::MAX.to_string();
        for (last, order_id) in [
            ("abc", None),
            (max.as_str(), Some(max.as_str())),
            ("18446744073709551616", None),
            ("007", None),
        ] {
            assert_eq!(
                super::order_id_from_location(&format!(
                    "https://api.schwabapi.com/trader/v1/accounts/ABC123/orders/{last}"
                ))
                .as_deref(),
                order_id,
                "{last:?}"
            );
        }
    }

    #[test]
    fn quota_key_hashes_app_key_instead_of_storing_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let app_key = "SUPER_SECRET_APP_KEY_1234567890A";
        let mut cfg = SchwabConfig::default();
        cfg.oauth.app_key = app_key.into();
        cfg.oauth.app_secret = "1234567890123456".into();
        cfg.oauth.token_store_kind = crate::auth::TokenStoreKind::File;
        cfg.oauth.tokens_file = dir.path().join("tokens.json");
        let client = SchwabClient::new(cfg).unwrap();
        assert!(!client.inner.quota_key.contains(app_key));
        let expected_prefix: String = Sha256::digest(app_key.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(client.inner.quota_key.starts_with(&expected_prefix));
    }
}
