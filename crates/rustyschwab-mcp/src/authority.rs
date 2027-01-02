//! Shared transactional authority and broker gateway. Bind behind a TLS proxy;
//! backend-service identities are privileged and separate from trading identities.
use crate::{
    identity::JwtVerifier,
    policy::{PrincipalPolicy, digest, intent_digest},
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header::RETRY_AFTER},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rustyschwab::{
    ErrorEnvelope, ErrorKind, SchwabClient,
    broker::TradingBackend,
    coordination::Lease,
    execution::{OrderJournal, SubmissionOutcome},
    paper::{PaperBroker, PaperEvent, PaperEventKind, PaperEventSource},
    remote::BackendRequest,
    risk::RiskProvider,
    types::trading::OrderRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};

#[derive(Debug, Clone)]
pub struct ServiceIdentity {
    pub subject: String,
    pub expires_at: u64,
}
#[async_trait::async_trait]
pub trait IdentityVerifier: Send + Sync {
    async fn verify(&self, token: &str) -> anyhow::Result<ServiceIdentity>;
}
#[async_trait::async_trait]
impl IdentityVerifier for JwtVerifier {
    async fn verify(&self, token: &str) -> anyhow::Result<ServiceIdentity> {
        let c = JwtVerifier::verify(self, token).await?;
        Ok(ServiceIdentity {
            subject: c.sub,
            expires_at: c.exp,
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Backend,
    Operator,
    Trader,
    PaperMarketData,
    PaperCalendar,
    PaperCorporateActions,
    PaperFault,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub subject: String,
    pub role: Role,
    #[serde(default)]
    pub policy: Option<PrincipalPolicy>,
}
/// Verified identity and grants loaded once in [`admit`] and passed to
/// handlers through request extensions.
#[derive(Clone, Debug)]
struct VerifiedAuth {
    identity: ServiceIdentity,
    grants: Arc<Vec<Grant>>,
}

impl VerifiedAuth {
    fn require(&self, role: Role) -> Result<(&ServiceIdentity, &[Grant]), StatusCode> {
        let now = jiff::Timestamp::now().as_second().max(0) as u64;
        if self.identity.expires_at <= now {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if !self
            .grants
            .iter()
            .any(|g| g.subject == self.identity.subject && g.role == role)
        {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok((&self.identity, self.grants.as_slice()))
    }
}

/// Re-read the policy for each request so removal applies without process restart.
pub struct Authority {
    pub client: Arc<dyn TradingBackend>,
    pub risk: Option<Arc<dyn RiskProvider>>,
    pub identity: Arc<dyn IdentityVerifier>,
    pub policy_file: PathBuf,
    /// Bounded gate for unauthenticated JWT verification / grant loading on
    /// general routes so floods cannot exhaust blocking threads.
    auth_capacity: Arc<tokio::sync::Semaphore>,
    /// Separate bounded gate for `/v1/operator` auth checks so floods on
    /// trading routes cannot starve operator halts.
    operator_auth_capacity: Arc<tokio::sync::Semaphore>,
    /// For callers whose token verifies; see [`admit`].
    capacity: Arc<tokio::sync::Semaphore>,
    /// Reserved for `/v1/operator`, so a halt still gets through when trading
    /// traffic holds every general slot.
    operator_capacity: Arc<tokio::sync::Semaphore>,
    /// For the unauthenticated `/livez` and `/readyz`, so probes neither
    /// crowd out traders nor fail because traders are busy.
    probe_capacity: Arc<tokio::sync::Semaphore>,
    /// Active in-flight local gateway audit attempt IDs skipped by
    /// `settle_stranded` and awaited on graceful shutdown.
    active_attempts: crate::journal::ActiveAttempts,
    pub required_accounts: Vec<String>,
    notifier: Option<crate::approvals::Notifier>,
    /// The live client, through which a worker's order is screened before
    /// `risk` judges it; paper has none.
    market: Option<Arc<SchwabClient>>,
    /// The client's clock, or the paper venue's state store's: what the
    /// principals' journals are dated and judged by.
    clock: Arc<dyn rustyschwab::clock::Clock>,
}
impl std::fmt::Debug for Authority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authority")
            .field("mode", &self.client.mode())
            .field("policy_file", &self.policy_file)
            .field("required_accounts", &self.required_accounts.len())
            .finish_non_exhaustive()
    }
}
impl Authority {
    pub fn new(
        client: Arc<SchwabClient>,
        risk: Arc<dyn RiskProvider>,
        identity: Arc<dyn IdentityVerifier>,
        policy_file: PathBuf,
        required_accounts: Vec<String>,
    ) -> Self {
        Self {
            market: Some(client.clone()),
            clock: client.client_config().clock.clone(),
            client,
            risk: Some(risk),
            identity,
            policy_file,
            required_accounts,
            auth_capacity: Arc::new(tokio::sync::Semaphore::new(32)),
            operator_auth_capacity: Arc::new(tokio::sync::Semaphore::new(8)),
            capacity: Arc::new(tokio::sync::Semaphore::new(16)),
            operator_capacity: Arc::new(tokio::sync::Semaphore::new(4)),
            probe_capacity: Arc::new(tokio::sync::Semaphore::new(4)),
            active_attempts: crate::journal::ActiveAttempts::new(),
            notifier: None,
        }
    }
    /// Paper execution uses the same verified identity, policy, approval and lease routes.
    pub fn new_paper(
        client: Arc<PaperBroker>,
        identity: Arc<dyn IdentityVerifier>,
        policy_file: PathBuf,
    ) -> Self {
        let required_accounts = client.config().accounts.keys().cloned().collect();
        Self {
            clock: client.order_journal().database().clock().clone(),
            client,
            risk: None,
            identity,
            policy_file,
            required_accounts,
            auth_capacity: Arc::new(tokio::sync::Semaphore::new(32)),
            operator_auth_capacity: Arc::new(tokio::sync::Semaphore::new(8)),
            capacity: Arc::new(tokio::sync::Semaphore::new(16)),
            operator_capacity: Arc::new(tokio::sync::Semaphore::new(4)),
            probe_capacity: Arc::new(tokio::sync::Semaphore::new(4)),
            active_attempts: crate::journal::ActiveAttempts::new(),
            notifier: None,
            market: None,
        }
    }
    /// Tell operators through `notifier` when a trader's intent first
    /// needs their approval, as the MCP server does.
    #[must_use]
    pub fn with_approval_notifier(mut self, notifier: Option<crate::approvals::Notifier>) -> Self {
        self.notifier = notifier;
        self
    }
    /// Shared tracker for local in-flight gateway dispatch tasks.
    pub fn active_attempts(&self) -> &crate::journal::ActiveAttempts {
        &self.active_attempts
    }
    pub fn validate(&self) -> anyhow::Result<()> {
        let grants = self.grants()?;
        for grant in &grants {
            if grant.role == Role::Trader
                && let Some(policy) = &grant.policy
            {
                if policy.all_accounts {
                    anyhow::ensure!(
                        !self.required_accounts.is_empty(),
                        "Trader {} grants all_accounts but authority has no required_accounts",
                        policy.name
                    );
                } else {
                    for account in &policy.accounts {
                        anyhow::ensure!(
                            self.required_accounts.contains(account),
                            "Trader {} references account {} not in authority required_accounts",
                            policy.name,
                            rustyschwab::utils::mask_account(account)
                        );
                    }
                }
            }
        }
        Ok(())
    }
    fn grants(&self) -> anyhow::Result<Vec<Grant>> {
        load_grants(&self.policy_file)
    }
    /// The identity a request's bearer token proves, if it is current. Says
    /// nothing of what the identity may do; [`authenticate`](Self::authenticate)
    /// checks that against the grants.
    async fn verify_bearer(&self, headers: &HeaderMap) -> Result<ServiceIdentity, StatusCode> {
        let token = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .filter(|s| (32..=16384).contains(&s.len()))
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let identity = self
            .identity
            .verify(token)
            .await
            .map_err(|_| StatusCode::UNAUTHORIZED)?;
        let now = jiff::Timestamp::now().as_second().max(0) as u64;
        if identity.expires_at <= now {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(identity)
    }
    async fn authenticate_any(&self, headers: &HeaderMap) -> Result<VerifiedAuth, StatusCode> {
        let identity = self.verify_bearer(headers).await?;
        // Read per request, so a revoked grant takes effect at once; off
        // the async workers, since the file may be up to a megabyte.
        let path = self.policy_file.clone();
        let grants = tokio::task::spawn_blocking(move || load_grants(&path))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(VerifiedAuth {
            identity,
            grants: Arc::new(grants),
        })
    }
    async fn authenticate(
        &self,
        headers: &HeaderMap,
        role: Role,
    ) -> Result<VerifiedAuth, StatusCode> {
        let verified = self.authenticate_any(headers).await?;
        let _ = verified.require(role)?;
        Ok(verified)
    }
    fn journal(&self, principal: &str) -> OrderJournal {
        OrderJournal::with_clock(
            self.client
                .principal_journal_path(&digest(principal.as_bytes())),
            self.clock.clone(),
        )
    }
}
/// Read and check the grants file: bounded, one grant per subject, and a
/// validated trading policy on every trader and on no one else.
fn load_grants(path: &std::path::Path) -> anyhow::Result<Vec<Grant>> {
    let bytes = crate::read_config(path)?;
    let grants: Vec<Grant> = serde_json::from_slice(&bytes)?;
    let mut subjects = std::collections::HashSet::new();
    let mut names = std::collections::HashSet::new();
    for grant in &grants {
        anyhow::ensure!(
            !grant.subject.trim().is_empty() && subjects.insert(&grant.subject),
            "Duplicate/empty subject"
        );
        if grant.role == Role::Trader {
            let policy = grant
                .policy
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Trader policy required"))?;
            policy.validate()?;
            // The gateway sees a trader's requests, not a session, so it
            // cannot tell silence; accepting the field would only pretend.
            anyhow::ensure!(
                policy.dead_man_secs.is_none(),
                "dead_man_secs is enforced by rustyschwab-mcp principals, not by the authority gateway"
            );
            anyhow::ensure!(
                policy.identity_subject.as_deref() == Some(&grant.subject)
                    && names.insert(&policy.name),
                "Trader subject/name mismatch"
            );
        } else {
            anyhow::ensure!(grant.policy.is_none(), "Only traders have trading policies");
        }
    }
    Ok(grants)
}
pub fn router(state: Arc<Authority>) -> Router {
    Router::new()
        .route("/livez", get(|| async { Json(json!({"live":true})) }))
        .route("/readyz", get(ready))
        .route("/v1/backend", post(backend))
        .route("/v1/operator", post(operator))
        .route("/v1/lease", post(lease))
        .route("/v1/orders", post(order))
        .route("/v1/paper/events", post(paper_event))
        .route("/v1/paper/account", post(paper_account))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(state.clone(), admit))
        .with_state(state)
}
async fn admit(
    State(state): State<Arc<Authority>>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !crate::network::is_loopback_request(request.headers()) {
        return response(Err(StatusCode::FORBIDDEN.into()));
    }
    // A permit is held while the handler reads the body, so a lane open to
    // anyone could be filled with slow bodies and lock out every caller.
    // Only the probes, which take no body, are admitted unauthenticated.
    // Unauthenticated JWT verification and grant loading are bounded by a
    // dedicated semaphore before running; the verified identity and grants
    // are attached to request extensions so handlers never verify or parse
    // them a second time.
    let lane = match request.uri().path() {
        "/livez" | "/readyz" => &state.probe_capacity,
        "/v1/operator" => {
            let Ok(auth_permit) = state.operator_auth_capacity.clone().try_acquire_owned() else {
                return response(Err(StatusCode::SERVICE_UNAVAILABLE.into()));
            };
            let verified = match state.authenticate(request.headers(), Role::Operator).await {
                Ok(verified) => verified,
                Err(code) => return response(Err(code.into())),
            };
            drop(auth_permit);
            request.extensions_mut().insert(verified);
            &state.operator_capacity
        }
        _ => {
            let Ok(auth_permit) = state.auth_capacity.clone().try_acquire_owned() else {
                return response(Err(StatusCode::SERVICE_UNAVAILABLE.into()));
            };
            let verified = match state.authenticate_any(request.headers()).await {
                Ok(verified) => verified,
                Err(code) => return response(Err(code.into())),
            };
            drop(auth_permit);
            request.extensions_mut().insert(verified);
            &state.capacity
        }
    };
    let Ok(_permit) = lane.clone().try_acquire_owned() else {
        return response(Err(StatusCode::SERVICE_UNAVAILABLE.into()));
    };
    tokio::time::timeout(Duration::from_secs(35), next.run(request))
        .await
        .unwrap_or_else(|_| response(Err(StatusCode::GATEWAY_TIMEOUT.into())))
}
async fn ready(State(state): State<Arc<Authority>>) -> Response {
    match tokio::time::timeout(
        Duration::from_secs(2),
        state.client.readiness(
            &state.required_accounts,
            crate::status::baseline_max_age_ms(),
        ),
    )
    .await
    {
        Ok(Ok(report)) => (
            if report.trading_ready {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            },
            Json({
                let mut value = json!(report);
                value["mode"] = json!(state.client.mode());
                value
            }),
        )
            .into_response(),
        _ => response(Err(StatusCode::SERVICE_UNAVAILABLE.into())),
    }
}
/// A refused request. Protocol refusals (authentication, capacity, limits)
/// carry only a status; SDK failures cross the wire as an [`ErrorEnvelope`]
/// so a `RemoteBackend` recovers the typed error.
enum Denial {
    Status(StatusCode),
    Error(rustyschwab::Error),
}
impl From<StatusCode> for Denial {
    fn from(code: StatusCode) -> Self {
        Self::Status(code)
    }
}
impl From<rustyschwab::Error> for Denial {
    fn from(error: rustyschwab::Error) -> Self {
        Self::Error(error)
    }
}
const OPAQUE_DENIAL: &str = "authority request denied or incomplete";
const OPAQUE_FAILURE: &str = "authority-side failure; consult the authority log";
fn status_for(envelope: &ErrorEnvelope) -> StatusCode {
    match envelope.kind {
        ErrorKind::InvalidParameter => StatusCode::BAD_REQUEST,
        // The venue's own answer to a caller mistake (a paper 404 for an
        // unknown account, a Schwab 400 for an untradable symbol) crosses the
        // gateway as is; its session and server failures are ours to report.
        ErrorKind::Broker => match envelope.status.and_then(|s| StatusCode::from_u16(s).ok()) {
            Some(status)
                if status.is_client_error()
                    && status != StatusCode::UNAUTHORIZED
                    && status != StatusCode::FORBIDDEN =>
            {
                status
            }
            _ => StatusCode::BAD_GATEWAY,
        },
        ErrorKind::ApprovalInvalid => StatusCode::FORBIDDEN,
        ErrorKind::Duplicate
        | ErrorKind::ReconciliationRequired
        | ErrorKind::OwnershipLost
        | ErrorKind::SubmissionUnknown => StatusCode::CONFLICT,
        ErrorKind::RiskDenied | ErrorKind::BaselineStale => StatusCode::UNPROCESSABLE_ENTITY,
        ErrorKind::Halted => StatusCode::LOCKED,
        ErrorKind::RateLimit => StatusCode::TOO_MANY_REQUESTS,
        ErrorKind::Storage
        | ErrorKind::Remote
        | ErrorKind::CircuitOpen
        | ErrorKind::LeaseBusy
        | ErrorKind::StateBusy
        | ErrorKind::Suspended => StatusCode::SERVICE_UNAVAILABLE,
        ErrorKind::Timeout => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
/// Messages the SDK authors for the caller cross the wire verbatim; anything
/// describing the authority's own internals is logged here and replaced.
fn envelope(error: &rustyschwab::Error) -> ErrorEnvelope {
    let mut envelope = ErrorEnvelope::from(error);
    let relays_message = matches!(
        envelope.kind,
        ErrorKind::InvalidParameter
            | ErrorKind::Halted
            | ErrorKind::Suspended
            | ErrorKind::RiskDenied
            | ErrorKind::BaselineStale
            | ErrorKind::Duplicate
            | ErrorKind::ApprovalInvalid
            | ErrorKind::ReconciliationRequired
            | ErrorKind::SubmissionUnknown
            | ErrorKind::OwnershipLost
            | ErrorKind::LeaseBusy
            | ErrorKind::StateBusy
            | ErrorKind::CircuitOpen
            | ErrorKind::RateLimit
            | ErrorKind::Timeout
            | ErrorKind::Broker
    );
    if !relays_message {
        tracing::warn!(kind = %envelope.kind, %error, "authority request failed");
        envelope.message = OPAQUE_FAILURE.into();
    }
    envelope
}
/// Seconds a caller is told to wait before it asks again when the authority's
/// state file stayed busy. The authority has already waited five seconds for
/// the turn, and what held it is another writer's transactions, which take
/// milliseconds: one second lets the queue move without every caller asking
/// again at once.
const STATE_BUSY_RETRY_AFTER: &str = "1";
fn response(result: Result<Value, Denial>) -> Response {
    match result {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(Denial::Status(code)) => {
            (code, Json(json!({ "error": OPAQUE_DENIAL }))).into_response()
        }
        Err(Denial::Error(error)) => {
            let envelope = envelope(&error);
            let status = status_for(&envelope);
            if envelope.kind == ErrorKind::StateBusy {
                return (
                    status,
                    [(RETRY_AFTER, STATE_BUSY_RETRY_AFTER)],
                    Json(envelope),
                )
                    .into_response();
            }
            (status, Json(envelope)).into_response()
        }
    }
}
/// The least credential lifetime a gateway submission must have left: room
/// for the SDK's own deadline and an answer.
const MIN_DISPATCH_ALLOWANCE: Duration = Duration::from_secs(15);
fn allowance(identity: &ServiceIdentity) -> Duration {
    Duration::from_secs(
        identity
            .expires_at
            .saturating_sub(jiff::Timestamp::now().as_second().max(0) as u64)
            .min(30),
    )
}
async fn backend(
    State(state): State<Arc<Authority>>,
    Extension(verified): Extension<VerifiedAuth>,
    Json(mut request): Json<BackendRequest>,
) -> Response {
    response(
        async {
            let (identity, _) = verified.require(Role::Backend)?;
            if let BackendRequest::SetHalt { reason, operator } = &mut request {
                if reason.is_none() {
                    return Err(StatusCode::FORBIDDEN.into());
                }
                *operator = identity.subject.clone();
            }
            let risk = state.risk.as_deref().ok_or(StatusCode::FORBIDDEN)?;
            let value = tokio::time::timeout(allowance(identity), async {
                // A worker's order reaches the provider here, not through
                // the client that owns it, so it is screened here.
                if let Some(market) = &state.market {
                    request.screen(risk, market).await?;
                }
                request
                    .execute(
                        state.client.execution_store().as_ref(),
                        state.client.coordinator().as_ref(),
                        risk,
                    )
                    .await
            })
            .await
            .map_err(|_| StatusCode::GATEWAY_TIMEOUT)??;
            if serde_json::to_vec(&value)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .len()
                > 8 * 1024 * 1024
            {
                return Err(StatusCode::PAYLOAD_TOO_LARGE.into());
            }
            Ok(value)
        }
        .await,
    )
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperatorRequest {
    Approve {
        principal: String,
        digest: String,
        expires_at: i64,
    },
    Revoke {
        principal: String,
        digest: String,
    },
    Halt {
        reason: String,
    },
    Resume,
    Resolve {
        principal: String,
        attempt: String,
        evidence: String,
    },
    Status,
    /// Intents `principal` asked for in the last `hours` that await
    /// approval, each described as the order it binds.
    Pending {
        principal: String,
        #[serde(default = "default_pending_hours")]
        hours: i64,
    },
    /// Halt submissions, then cancel every working order on the accounts
    /// this authority serves.
    Kill {
        reason: String,
    },
}
fn default_pending_hours() -> i64 {
    24
}
async fn operator(
    State(state): State<Arc<Authority>>,
    Extension(verified): Extension<VerifiedAuth>,
    Json(request): Json<OperatorRequest>,
) -> Response {
    response(
        async {
            let (identity, grants) = verified.require(Role::Operator)?;
            let operation = async {
                // Operators may only act on principals they do not trade as.
                let journal = |name: &str| -> Result<OrderJournal, StatusCode> {
                    let delegated = grants.iter().any(|g| {
                        g.role == Role::Trader
                            && g.subject != identity.subject
                            && g.policy.as_ref().is_some_and(|p| p.name == name)
                    });
                    if !delegated {
                        return Err(StatusCode::FORBIDDEN);
                    }
                    Ok(state.journal(name))
                };
                match request {
                    OperatorRequest::Approve {
                        principal,
                        digest,
                        expires_at,
                    } => {
                        journal(&principal)?
                            .approve(&principal, &digest, &identity.subject, expires_at)
                            .await?
                    }
                    OperatorRequest::Revoke { principal, digest } => {
                        journal(&principal)?
                            .revoke_approval(&digest, &identity.subject)
                            .await?
                    }
                    OperatorRequest::Resolve {
                        principal,
                        attempt,
                        evidence,
                    } => {
                        if evidence.trim().is_empty() {
                            return Err(StatusCode::BAD_REQUEST.into());
                        }
                        let outcome = SubmissionOutcome::Reconciled {
                            evidence: format!("Verified operator {}: {evidence}", identity.subject),
                        };
                        journal(&principal)?.finish(&attempt, outcome).await?
                    }
                    OperatorRequest::Halt { reason } => {
                        state
                            .client
                            .halt_submissions(&reason, &identity.subject)
                            .await?
                    }
                    OperatorRequest::Resume => {
                        state.client.clear_operator_halt(&identity.subject).await?
                    }
                    OperatorRequest::Status => {
                        let halted = state.client.operator_halt().await?;
                        let pending = state.client.execution_store().pending_count().await?;
                        return Ok(json!({
                            "operator_halt": halted,
                            "pending_submissions": pending,
                        }));
                    }
                    OperatorRequest::Pending { principal, hours } => {
                        let journal = journal(&principal)?;
                        let since = journal.database().clock().now().as_millisecond()
                            - hours.clamp(1, 24 * 30) * 3_600_000;
                        let intents: Vec<_> = journal
                            .intents(None, since, 500)
                            .await?
                            .into_iter()
                            .filter(|i| i.state == rustyschwab::execution::IntentState::Awaiting)
                            .map(|i| {
                                json!({
                                    "digest": i.digest,
                                    "tool": i.tool,
                                    "order": crate::approvals::describe(&i.tool, &i.arguments),
                                    "rationale": i.arguments.get("rationale"),
                                    "lastSeen": i.last_seen,
                                    "seen": i.seen,
                                })
                            })
                            .collect();
                        return Ok(json!({ "intents": intents }));
                    }
                    OperatorRequest::Kill { reason } => {
                        state
                            .client
                            .halt_submissions(&reason, &identity.subject)
                            .await?;
                        let accounts = state.required_accounts.clone();
                        let client = state.client.clone();
                        let masked_accounts: Vec<Value> = accounts
                            .iter()
                            .map(|a| json!({"account": rustyschwab::utils::mask_account(a)}))
                            .collect();
                        let cancel_task = tokio::spawn(async move {
                            let futs = accounts.into_iter().map(|account| {
                                let client = client.clone();
                                async move {
                                    let masked = rustyschwab::utils::mask_account(&account);
                                    let orders = match tokio::time::timeout(
                                        Duration::from_secs(120),
                                        client.cancel_working_orders(&account),
                                    )
                                    .await
                                    {
                                        Ok(Ok(outcomes)) => outcomes
                                            .into_iter()
                                            .map(|(id, outcome)| {
                                                json!({"orderId": id, "cancelled": outcome.is_ok()})
                                            })
                                            .collect::<Vec<_>>(),
                                        Ok(Err(error)) => {
                                            tracing::warn!(account = %masked, %error, "kill switch could not list orders");
                                            vec![json!({"error": "could not list working orders"})]
                                        }
                                        Err(_) => {
                                            tracing::warn!(account = %masked, "kill switch cancel timed out");
                                            vec![json!({"error": "cancel timed out"})]
                                        }
                                    };
                                    json!({"account": masked, "orders": orders})
                                }
                            });
                            futures_util::future::join_all(futs).await
                        });
                        // Wait up to the caller's remaining allowance; if it expires,
                        // keep cancelling all remaining accounts detached.
                        match tokio::time::timeout(allowance(identity), cancel_task).await {
                            Ok(Ok(report)) => {
                                return Ok(json!({"halted": true, "accounts": report}));
                            }
                            Ok(Err(_)) => {
                                return Ok(json!({"halted": true, "accounts": masked_accounts, "error": "cancel task failed"}));
                            }
                            Err(_) => {
                                return Ok(json!({"halted": true, "continuing": true, "accounts": masked_accounts}));
                            }
                        }
                    }
                }
                Ok(json!({"ok":true}))
            };
            tokio::time::timeout(allowance(identity), operation)
                .await
                .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        }
        .await,
    )
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum LeaseRequest {
    Acquire,
    Renew { lease: Lease },
    Release { lease: Lease },
}
async fn lease(
    State(state): State<Arc<Authority>>,
    Extension(verified): Extension<VerifiedAuth>,
    Json(request): Json<LeaseRequest>,
) -> Response {
    response(
        async {
            let (identity, _) = verified.require(Role::Trader)?;
            let coordinator = state.client.coordinator();
            let operation = async {
                let value = match request {
                    LeaseRequest::Acquire => serde_json::to_value(
                        coordinator
                            .acquire("gateway", &identity.subject, Duration::from_secs(30))
                            .await?,
                    ),
                    LeaseRequest::Renew { lease } => {
                        check_owner(&lease, identity)?;
                        serde_json::to_value(
                            coordinator.renew(&lease, Duration::from_secs(30)).await?,
                        )
                    }
                    LeaseRequest::Release { lease } => {
                        check_owner(&lease, identity)?;
                        coordinator.release(&lease).await?;
                        Ok(json!({"ok":true}))
                    }
                };
                value.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into())
            };
            tokio::time::timeout(allowance(identity), operation)
                .await
                .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        }
        .await,
    )
}
fn check_owner(lease: &Lease, identity: &ServiceIdentity) -> Result<(), StatusCode> {
    if lease.resource != "gateway" || lease.owner != identity.subject {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayRequest {
    pub request_id: String,
    pub account_hash: String,
    pub action: GatewayAction,
    pub lease: Option<Lease>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GatewayAction {
    Place {
        order: OrderRequest,
    },
    Replace {
        order_id: String,
        order: OrderRequest,
    },
    Cancel {
        order_id: String,
    },
}
async fn order(
    State(state): State<Arc<Authority>>,
    Extension(verified): Extension<VerifiedAuth>,
    Json(mut request): Json<GatewayRequest>,
) -> Response {
    response(
        async {
            let (identity, grants) = verified.require(Role::Trader)?;
            if uuid::Uuid::parse_str(&request.request_id).is_err()
                || request.account_hash.is_empty()
                || !request
                    .account_hash
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(StatusCode::BAD_REQUEST.into());
            }
            let base_principal = grants
                .iter()
                .find(|g| g.subject == identity.subject)
                .and_then(|g| g.policy.clone())
                .ok_or(StatusCode::FORBIDDEN)?;
            let mut principal = base_principal.clone();
            let cancel = matches!(request.action, GatewayAction::Cancel { .. });
            let (tool, args) = match &request.action {
                GatewayAction::Place { order } => (
                    "place_order",
                    json!({"account_hash":request.account_hash,"order":order}),
                ),
                GatewayAction::Replace { order_id, order } => (
                    "replace_order",
                    json!({"account_hash":request.account_hash,"order_id":order_id,"order":order}),
                ),
                GatewayAction::Cancel { order_id } => (
                    "cancel_order",
                    json!({"account_hash":request.account_hash,"order_id":order_id}),
                ),
            };
            if let Some(id) = args.get("order_id").and_then(Value::as_str)
                && !rustyschwab::execution::is_broker_order_id(id)
            {
                return Err(StatusCode::BAD_REQUEST.into());
            }
            if !cancel {
                let held = request.lease.as_ref().ok_or(StatusCode::FORBIDDEN)?;
                check_owner(held, identity)?;
                if !state.client.coordinator().valid(held).await? {
                    return Err(rustyschwab::Error::OwnershipLost.into());
                }
            }
            let audit = state.journal(&principal.name);
            if !cancel {
                use rustyschwab::execution::ExecutionStore;
                // An earlier dispatch interrupted by a process exit would
                // block this one (and may hold its approval): settle it
                // first, from the venue's journal, where that decides it.
                // Skip attempts currently active in this process so a live
                // dispatch is never settled out from under itself.
                let venue = state.client.execution_store();
                for record in audit
                    .unresolved_records(&principal.name)
                    .await
                    .unwrap_or_default()
                {
                    if state.active_attempts.contains(&record.attempt_id) {
                        continue;
                    }
                    if let Err(e) =
                        crate::journal::settle_stranded(&audit, venue.as_ref(), &record.attempt_id)
                            .await
                    {
                        tracing::warn!(attempt = %record.attempt_id, error = %e, "could not settle a stranded dispatch");
                    }
                }
            }
            let digest = intent_digest(tool, &args);
            // The operator's delegation in force, as on the MCP path.
            if !cancel {
                crate::delegation::apply(&mut principal, &audit).await?;
            }
            principal.approved_intents.clear();
            let mut approved_digest = false;
            if audit.is_approved(&principal.name, &digest).await? {
                let operator = audit.approval_operator(&digest).await?;
                if grants.iter().any(|g| {
                    g.role == Role::Operator
                        && g.subject != identity.subject
                        && Some(&g.subject) == operator.as_ref()
                }) {
                    principal.approved_intents.insert(digest.clone());
                    approved_digest = true;
                }
            }
            if let Err(failure) = principal.authorize(tool, &args) {
                // Recorded for review, as on the MCP path: the operator
                // approves an order, not a digest.
                if failure.code == crate::contract::FailureCode::ApprovalRequired {
                    let dispatched = crate::policy::tag_intent(args.clone(), &digest);
                    match audit
                        .record_intent(&principal.name, &digest, tool, &dispatched)
                        .await
                    {
                        Ok(1) => {
                            if let Some(notifier) = &state.notifier {
                                notifier.notify(&principal.name, &digest, tool, &dispatched);
                            }
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!(
                            error = %e,
                            "could not record an intent awaiting approval"
                        ),
                    }
                }
                return Err(StatusCode::FORBIDDEN.into());
            }
            if !cancel {
                // As on the MCP path: the price collar, before the audit
                // consumes an approval.
                crate::guardrails::check_collar(
                    &principal,
                    state.client.as_ref(),
                    &args,
                    state.clock.now().as_millisecond(),
                )
                .await?;
                // Re-check delegation right before `begin_once()` in case a
                // grant lapsed or was revoked while `check_collar` ran.
                principal = base_principal;
                crate::delegation::apply(&mut principal, &audit).await?;
                principal.approved_intents.clear();
                if approved_digest {
                    principal.approved_intents.insert(digest.clone());
                }
                if principal.authorize(tool, &args).is_err() {
                    return Err(StatusCode::FORBIDDEN.into());
                }
            }
            // As on the MCP path: an untagged order is tagged with its intent
            // digest, so resubmitting the identical order under a fresh
            // request_id is a duplicate at the SDK's tag check, not a second
            // order. The digest (what operators approve) is of the untagged form.
            let args = if cancel {
                args
            } else {
                crate::policy::tag_intent(args, &digest)
            };
            if let GatewayAction::Place { order } | GatewayAction::Replace { order, .. } =
                &mut request.action
                && order.tag.is_none()
            {
                order.tag = Some(crate::policy::intent_tag(&digest));
            }
            let consumes_approval = !cancel && principal.approval_applies(tool, &args);
            let key = if consumes_approval {
                // As on the MCP path: refuse a halted or suspended submission
                // before the audit consumes its one-use approval.
                state.client.submission_admission().await?;
                digest
            } else {
                format!("gateway:{}:{}", principal.name, request.request_id)
            };
            let scope = if cancel {
                format!("{}:cancel:{}", principal.name, request.request_id)
            } else {
                principal.name.clone()
            };
            // A submission that cannot finish inside the caller's
            // credential is refused before it is audited, not abandoned
            // after.
            if allowance(identity) < MIN_DISPATCH_ALLOWANCE {
                return Err(StatusCode::UNAUTHORIZED.into());
            }
            let attempt = audit
                .begin_once(
                    &scope,
                    tool,
                    json!({"request_id":request.request_id,"arguments":args}),
                    Some(key),
                )
                .await?;
            // Guard against premature `settle_stranded` and track for graceful
            // shutdown drain for the entire lifetime of this dispatch.
            let in_flight = state.active_attempts.track(attempt.clone());
            // From the audit record on, the dispatch runs on its own task:
            // a caller that disconnects or times out abandons only the
            // answer, and the record still reaches its outcome.
            let client = state.client.clone();
            let account = request.account_hash.clone();
            let lease = request.lease.clone();
            let budget = {
                let audit = audit.clone();
                let attempt = attempt.clone();
                let tool = tool.to_owned();
                async move {
                    // Judged with the audit record open, as on the MCP path.
                    crate::guardrails::check_budget(&principal, &audit, &tool, &args, &attempt)
                        .await
                }
            };
            let execute = {
                let audit = audit.clone();
                let attempt = attempt.clone();
                async move {
                    budget.await?;
                    // Confirm the audit row is still unresolved before
                    // dispatching to the venue.
                    match audit.record(&attempt).await? {
                        Some(record) if record.outcome.is_none() => {}
                        Some(_) => {
                            return Ok::<_, rustyschwab::Error>((None, true));
                        }
                        None => {
                            return Err(rustyschwab::Error::Storage(
                                "Submission audit record missing before dispatch".into(),
                            ));
                        }
                    }
                    let outcome = match request.action {
                        GatewayAction::Place { order } => client
                            .place_order_fenced(&account, &order, lease.as_ref().unwrap())
                            .await
                            .map(Some),
                        GatewayAction::Replace { order_id, order } => client
                            .replace_order_fenced(
                                &account,
                                &order_id,
                                &order,
                                lease.as_ref().unwrap(),
                            )
                            .await
                            .map(Some),
                        GatewayAction::Cancel { order_id } => client
                            .cancel_order(&account, &order_id)
                            .await
                            .map(|_| None),
                    }?;
                    Ok((outcome, false))
                }
            };
            let mode = state.client.mode();
            let finish = {
                let audit = audit.clone();
                let attempt = attempt.clone();
                async move {
                    let _in_flight = in_flight;
                    match execute.await {
                        Ok((_, true)) => (
                            Err(rustyschwab::Error::Duplicate(
                                "Submission was resolved before dispatch; it was not sent".into(),
                            )),
                            false,
                        ),
                        Ok((result, false)) => {
                            let outcome = SubmissionOutcome::Accepted {
                                order_id: result.as_ref().and_then(|r| r.order_id.clone()),
                            };
                            let recorded = audit.finish(&attempt, outcome).await.is_ok();
                            (Ok(result), recorded)
                        }
                        Err(error)
                            if !matches!(error, rustyschwab::Error::SubmissionUnknown { .. })
                                && !(cancel && error.is_retryable()) =>
                        {
                            let recorded = audit
                                .finish(&attempt, SubmissionOutcome::Rejected)
                                .await
                                .is_ok();
                            // Refused before anything reached the broker: as
                            // on the MCP path, the approval is not spent.
                            if recorded
                                && consumes_approval
                                && crate::contract::refusal_keeps_approval(error.kind())
                                && let Err(e) = audit.refund_approval(&attempt).await
                            {
                                tracing::warn!(%attempt, error = %e, "approval refund failed; it stays spent");
                            }
                            (Err(error), recorded)
                        }
                        Err(error) => (Err(error), false),
                    }
                }
            };
            let task = tokio::spawn(finish);
            match tokio::time::timeout(allowance(identity), task).await {
                Ok(Ok((Ok(result), true))) => {
                    Ok(json!({"mode":mode,"status":"accepted","attempt_id":attempt,"result":result}))
                }
                Ok(Ok((Err(error), true))) => {
                    Ok(json!({"mode":mode,"status":"rejected","attempt_id":attempt,"error":envelope(&error)}))
                }
                // Ambiguous, unrecorded, or still running past the caller's
                // credential: the record settles on its own task.
                _ => Ok(json!({"mode":mode,"status":"unknown","attempt_id":attempt})),
            }
        }
        .await,
    )
}

// Market ingestion is a privileged operation; trading users cannot invent fills.
async fn paper_event(
    State(state): State<Arc<Authority>>,
    Extension(verified): Extension<VerifiedAuth>,
    Json(event): Json<PaperEvent>,
) -> Response {
    response(
        async {
            let role = match &event.kind {
                PaperEventKind::Quote { .. }
                | PaperEventKind::Clock
                | PaperEventKind::Disconnect => Role::PaperMarketData,
                PaperEventKind::Session { .. } => Role::PaperCalendar,
                PaperEventKind::Dividend { .. } | PaperEventKind::Split { .. } => {
                    Role::PaperCorporateActions
                }
                PaperEventKind::Fault { .. } => Role::PaperFault,
            };
            let (identity, _) = verified.require(role)?;
            let paper = state.client.paper().ok_or(StatusCode::NOT_FOUND)?;
            let result = paper
                .apply_from(
                    event,
                    PaperEventSource::Authority {
                        subject: identity.subject.clone(),
                    },
                )
                .await?;
            serde_json::to_value(result).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into())
        }
        .await,
    )
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PaperAccountQuery {
    account: String,
    #[serde(default)]
    after_id: u64,
}
async fn paper_account(
    State(state): State<Arc<Authority>>,
    Extension(verified): Extension<VerifiedAuth>,
    Json(query): Json<PaperAccountQuery>,
) -> Response {
    response(
        async {
            let (identity, grants) = verified.require(Role::Trader)?;
            let policy = grants
                .iter()
                .find(|g| g.subject == identity.subject)
                .and_then(|g| g.policy.as_ref())
                .ok_or(StatusCode::FORBIDDEN)?;
            if !policy.grants_account(&query.account) {
                return Err(StatusCode::FORBIDDEN.into());
            }
            let paper = state.client.paper().ok_or(StatusCode::NOT_FOUND)?;
            let snapshot = paper.snapshot(&query.account).await?;
            let orders = paper.orders(&query.account, query.after_id, 100).await?;
            Ok(json!({"mode":"paper","snapshot":snapshot,"orders":orders}))
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A busy state file is a temporary condition: `503` with the standard
    /// `Retry-After` hint and the typed envelope. Other failures that share
    /// the status carry no hint.
    #[test]
    fn a_busy_state_file_answers_503_with_retry_after() {
        let busy = response(Err(rustyschwab::Error::StateBusy(
            "the write turn did not come in time".into(),
        )
        .into()));
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(busy.headers()[RETRY_AFTER], "1");
        let other = response(Err(rustyschwab::Error::Storage("disk".into()).into()));
        assert_eq!(other.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(other.headers().get(RETRY_AFTER).is_none());
    }

    struct StaticIdentity(&'static str);
    #[async_trait::async_trait]
    impl IdentityVerifier for StaticIdentity {
        async fn verify(&self, _token: &str) -> anyhow::Result<ServiceIdentity> {
            Ok(ServiceIdentity {
                subject: self.0.into(),
                expires_at: jiff::Timestamp::now().as_second() as u64 + 120,
            })
        }
    }

    #[tokio::test]
    async fn validate_rejects_trader_accounts_not_in_required_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("policy.json");
        std::fs::write(
            &policy_path,
            json!([{
                "subject": "trader",
                "role": "trader",
                "policy": {
                    "name": "desk",
                    "identity_subject": "trader",
                    "tools": ["place_order"],
                    "accounts": ["A", "UNLISTED"],
                    "max_quantity": "1",
                    "max_notional": "100",
                    "price_collar_bps": 500
                }
            }])
            .to_string(),
        )
        .unwrap();
        let client = Arc::new(
            rustyschwab::SchwabClient::new(
                rustyschwab::config::ConfigBuilder::new()
                    .oauth(rustyschwab::OAuthConfig {
                        app_key: "k".repeat(32),
                        app_secret: "s".repeat(16),
                        tokens_file: dir.path().join("tokens.json"),
                        ..Default::default()
                    })
                    .streaming(None)
                    .build()
                    .unwrap(),
            )
            .unwrap(),
        );
        let risk = Arc::new(rustyschwab::risk::PortfolioRisk::new(
            client.order_journal().database().clone(),
            std::collections::HashMap::new(),
        ));
        let auth = Authority::new(
            client,
            risk,
            Arc::new(StaticIdentity("operator")),
            policy_path,
            vec!["A".into()],
        );
        let err = auth.validate().unwrap_err().to_string();
        assert!(err.contains("required_accounts"), "{err}");
    }

    #[tokio::test]
    async fn router_rejects_foreign_host_and_origin_and_blank_resolve_evidence() {
        use axum::{body::Body, extract::Request};
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("policy.json");
        std::fs::write(
            &policy_path,
            json!([
                {"subject": "ops", "role": "operator"},
                {
                    "subject": "trader",
                    "role": "trader",
                    "policy": {
                        "name": "desk",
                        "identity_subject": "trader",
                        "tools": ["place_order"],
                        "accounts": ["A"],
                        "max_quantity": "1",
                        "max_notional": "100",
                        "price_collar_bps": 500
                    }
                }
            ])
            .to_string(),
        )
        .unwrap();
        let client = Arc::new(
            rustyschwab::SchwabClient::new(
                rustyschwab::config::ConfigBuilder::new()
                    .oauth(rustyschwab::OAuthConfig {
                        app_key: "k".repeat(32),
                        app_secret: "s".repeat(16),
                        tokens_file: dir.path().join("tokens.json"),
                        ..Default::default()
                    })
                    .streaming(None)
                    .build()
                    .unwrap(),
            )
            .unwrap(),
        );
        let risk = Arc::new(rustyschwab::risk::PortfolioRisk::new(
            client.order_journal().database().clone(),
            std::collections::HashMap::new(),
        ));
        let app = router(Arc::new(Authority::new(
            client,
            risk,
            Arc::new(StaticIdentity("ops")),
            policy_path,
            vec!["A".into()],
        )));
        let foreign_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/livez")
                    .header("host", "evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(foreign_host.status(), StatusCode::FORBIDDEN);
        let with_origin = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/livez")
                    .header("host", "127.0.0.1")
                    .header("origin", "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(with_origin.status(), StatusCode::FORBIDDEN);
        let blank_resolve = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/operator")
                    .header("host", "127.0.0.1")
                    .header("authorization", format!("Bearer {}", "o".repeat(32)))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"action": "resolve", "principal": "desk", "attempt": "a1", "evidence": "   "})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blank_resolve.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn kill_cancels_accounts_concurrently_and_masks_account_ids() {
        use axum::{body::Body, extract::Request};
        use tower::ServiceExt;
        struct SlowKillBackend {
            db: rustyschwab::storage::StateDatabase,
            active: Arc<std::sync::atomic::AtomicUsize>,
            max_active: Arc<std::sync::atomic::AtomicUsize>,
            dir: std::path::PathBuf,
        }
        #[async_trait::async_trait]
        impl TradingBackend for SlowKillBackend {
            fn mode(&self) -> &'static str {
                "live"
            }
            fn execution_store(&self) -> Arc<dyn rustyschwab::execution::ExecutionStore> {
                Arc::new(OrderJournal::new(self.dir.join("orders.json")))
            }
            fn coordinator(&self) -> Arc<dyn rustyschwab::coordination::Coordinator> {
                panic!("unused")
            }
            fn principal_journal_path(&self, digest: &str) -> PathBuf {
                self.dir.join(format!("{digest}.json"))
            }
            fn begin_drain(&self) {}
            async fn readiness(
                &self,
                _accounts: &[String],
                _max_age_ms: i64,
            ) -> rustyschwab::Result<rustyschwab::readiness::Readiness> {
                panic!("unused")
            }
            async fn place_order_fenced(
                &self,
                _account: &str,
                _order: &OrderRequest,
                _lease: &Lease,
            ) -> rustyschwab::Result<rustyschwab_types::trading::OrderSubmitResponse> {
                panic!("unused")
            }
            async fn replace_order_fenced(
                &self,
                _account: &str,
                _id: &str,
                _order: &OrderRequest,
                _lease: &Lease,
            ) -> rustyschwab::Result<rustyschwab_types::trading::OrderSubmitResponse> {
                panic!("unused")
            }
            async fn cancel_order(&self, _account: &str, _id: &str) -> rustyschwab::Result<()> {
                Ok(())
            }
            async fn working_orders(&self, _account: &str) -> rustyschwab::Result<Vec<String>> {
                Ok(vec!["12345".into()])
            }
            async fn cancel_working_orders(
                &self,
                _account: &str,
            ) -> rustyschwab::Result<Vec<(String, rustyschwab::Result<()>)>> {
                let cur = self
                    .active
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                self.max_active
                    .fetch_max(cur, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(80)).await;
                self.active
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                Ok(vec![("12345".into(), Ok(()))])
            }
            async fn halt_submissions(
                &self,
                reason: &str,
                operator: &str,
            ) -> rustyschwab::Result<()> {
                let _ = (reason, operator, &self.db);
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("policy.json");
        std::fs::write(
            &policy_path,
            json!([{"subject": "ops", "role": "operator"}]).to_string(),
        )
        .unwrap();
        let max_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = Arc::new(SlowKillBackend {
            db: rustyschwab::storage::StateDatabase::new(dir.path().join("state.json")),
            active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            max_active: max_active.clone(),
            dir: dir.path().to_owned(),
        });
        let state = Arc::new(Authority {
            client: backend,
            risk: None,
            identity: Arc::new(StaticIdentity("ops")),
            policy_file: policy_path,
            auth_capacity: Arc::new(tokio::sync::Semaphore::new(4)),
            operator_auth_capacity: Arc::new(tokio::sync::Semaphore::new(4)),
            capacity: Arc::new(tokio::sync::Semaphore::new(4)),
            operator_capacity: Arc::new(tokio::sync::Semaphore::new(4)),
            probe_capacity: Arc::new(tokio::sync::Semaphore::new(4)),
            active_attempts: crate::journal::ActiveAttempts::new(),
            required_accounts: vec!["HASH_ONE_9999".into(), "HASH_TWO_8888".into()],
            notifier: None,
            market: None,
            clock: Arc::new(rustyschwab::clock::SystemClock),
        });
        let res = router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/operator")
                    .header("host", "127.0.0.1")
                    .header("authorization", format!("Bearer {}", "o".repeat(32)))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"action": "kill", "reason": "test"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["halted"], true);
        assert!(max_active.load(std::sync::atomic::Ordering::SeqCst) >= 2);
        let serialized = body.to_string();
        assert!(!serialized.contains("HASH_ONE_9999"), "{serialized}");
        assert!(!serialized.contains("HASH_TWO_8888"), "{serialized}");
        assert!(
            serialized.contains("9999") && serialized.contains("8888"),
            "{serialized}"
        );
    }
}
