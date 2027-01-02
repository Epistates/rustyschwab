//! Authenticated remote backends sharing one transactional authority.
//! Use the broker gateway when workers must not possess broker credentials.
use crate::{
    SchwabClient,
    coordination::{Coordinator, Lease},
    error::{Error, ErrorEnvelope, ErrorKind, Result},
    execution::{AuditEvent, ExecutionStore, SubmissionOutcome, SubmissionRecord},
    reconciliation::{AccountState, ReconciliationReport},
    risk::RiskProvider,
    types::trading::OrderRequest,
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "operation",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum BackendRequest {
    RevalidateFenced {
        account: String,
        attempt_id: String,
        order: OrderRequest,
        lease: Lease,
    },
    Begin {
        account: String,
        operation: String,
        request: Value,
        dedup_key: Option<String>,
    },
    Finish {
        id: String,
        outcome: SubmissionOutcome,
    },
    Arm {
        id: String,
    },
    Records,
    UnresolvedRecords {
        account: String,
    },
    SubmissionByTag {
        account: String,
        tag: String,
    },
    ForgetPlaceholder {
        account: String,
        order_id: String,
    },
    TagSpent {
        account: String,
        tag: String,
    },
    Invalidate {
        account: String,
        generation: u64,
    },
    Account {
        account: String,
    },
    Reconcile {
        account: String,
        generation: u64,
        started_at: i64,
        snapshot: Value,
        orders: Vec<Value>,
    },
    Audit {
        after: i64,
        limit: u32,
    },
    VerifyAudit,
    Health,
    Pending,
    PendingFor {
        accounts: Vec<String>,
    },
    Targets {
        account: String,
    },
    Track {
        account: String,
        order_id: String,
    },
    RecordOrder {
        account: String,
        order: Value,
    },
    Halt,
    SetHalt {
        reason: Option<String>,
        operator: String,
    },
    Quota {
        key: String,
        rps: u32,
        burst: u32,
    },
    Acquire {
        resource: String,
        owner: String,
        ttl: Duration,
    },
    Renew {
        lease: Lease,
        ttl: Duration,
    },
    ReleaseLease {
        lease: Lease,
    },
    Valid {
        lease: Lease,
    },
    Reserve {
        account: String,
        attempt_id: String,
        order: OrderRequest,
    },
    ReserveReplacement {
        account: String,
        attempt_id: String,
        order: OrderRequest,
        replaces: String,
    },
    Revalidate {
        account: String,
        attempt_id: String,
        order: OrderRequest,
    },
    ReleaseRisk {
        attempt_id: String,
    },
    CheckRisk {
        account: String,
        order: OrderRequest,
        replaces: Option<String>,
    },
    ObserveBaseline {
        account: String,
    },
    Screen {
        account: String,
        order: Box<OrderRequest>,
    },
}
impl BackendRequest {
    /// Screen the order a `Screen`, `Reserve`, `ReserveReplacement` or
    /// `CheckRisk` request carries ([`RiskProvider::screen`]) through `market`,
    /// as a client does before it journals or checks an order of its own. An
    /// authority whose provider reads the market calls this ahead of
    /// [`execute`](Self::execute); the other requests carry no order to
    /// screen.
    pub async fn screen(&self, risk: &dyn RiskProvider, market: &SchwabClient) -> Result<()> {
        match self {
            Self::Screen { account, order } => risk.screen(account, order, market).await,
            Self::Reserve { account, order, .. }
            | Self::ReserveReplacement { account, order, .. }
            | Self::CheckRisk { account, order, .. } => risk.screen(account, order, market).await,
            _ => Ok(()),
        }
    }
    /// Low-level state mutation requires a trusted backend-service identity.
    /// These operations are never exposed to ordinary trading principals.
    pub async fn execute(
        self,
        execution: &dyn ExecutionStore,
        coordinator: &dyn Coordinator,
        risk: &dyn RiskProvider,
    ) -> Result<Value> {
        let value = match self {
            Self::RevalidateFenced {
                account,
                attempt_id,
                order,
                lease,
            } => serde_json::to_value(
                risk.revalidate_fenced(&account, &attempt_id, &order, &lease)
                    .await?,
            )?,
            Self::Begin {
                account,
                operation,
                request,
                dedup_key,
            } => serde_json::to_value(
                execution
                    .begin_once(&account, &operation, request, dedup_key)
                    .await?,
            )?,
            Self::Finish { id, outcome } => {
                serde_json::to_value(execution.finish(&id, outcome).await?)?
            }
            Self::Arm { id } => serde_json::to_value(execution.arm(&id).await?)?,
            Self::Records => serde_json::to_value(execution.records().await?)?,
            Self::UnresolvedRecords { account } => {
                serde_json::to_value(execution.unresolved_records(&account).await?)?
            }
            Self::SubmissionByTag { account, tag } => {
                serde_json::to_value(execution.submission_by_tag(&account, &tag).await?)?
            }
            Self::ForgetPlaceholder { account, order_id } => {
                serde_json::to_value(execution.forget_placeholder(&account, &order_id).await?)?
            }
            Self::TagSpent { account, tag } => {
                serde_json::to_value(execution.tag_spent(&account, &tag).await?)?
            }
            Self::Invalidate {
                account,
                generation,
            } => serde_json::to_value(execution.invalidate_account(&account, generation).await?)?,
            Self::Account { account } => {
                serde_json::to_value(execution.account_state(&account).await?)?
            }
            Self::Reconcile {
                account,
                generation,
                started_at,
                snapshot,
                orders,
            } => serde_json::to_value(
                execution
                    .reconcile_snapshot(&account, generation, started_at, snapshot, orders)
                    .await?,
            )?,
            Self::Audit { after, limit } => {
                serde_json::to_value(execution.audit_page(after, limit).await?)?
            }
            Self::VerifyAudit => serde_json::to_value(execution.verify_audit().await?)?,
            Self::Health => serde_json::to_value(execution.healthcheck().await?)?,
            Self::Pending => serde_json::to_value(execution.pending_count().await?)?,
            Self::PendingFor { accounts } => {
                serde_json::to_value(execution.pending_count_for(&accounts).await?)?
            }
            Self::Targets { account } => {
                serde_json::to_value(execution.reconciliation_targets(&account).await?)?
            }
            Self::Track { account, order_id } => {
                serde_json::to_value(execution.track_order(&account, &order_id).await?)?
            }
            Self::RecordOrder { account, order } => {
                serde_json::to_value(execution.record_order(&account, order).await?)?
            }
            Self::Halt => serde_json::to_value(execution.operator_halt().await?)?,
            Self::SetHalt { reason, operator } => {
                if operator.trim().is_empty() {
                    return Err(Error::InvalidParameter("Operator must be nonempty".into()));
                }
                serde_json::to_value(execution.set_operator_halt(reason, &operator).await?)?
            }
            Self::Quota { key, rps, burst } => {
                serde_json::to_value(coordinator.quota(&key, rps, burst).await?)?
            }
            Self::Acquire {
                resource,
                owner,
                ttl,
            } => serde_json::to_value(coordinator.acquire(&resource, &owner, ttl).await?)?,
            Self::Renew { lease, ttl } => {
                serde_json::to_value(coordinator.renew(&lease, ttl).await?)?
            }
            Self::ReleaseLease { lease } => {
                serde_json::to_value(coordinator.release(&lease).await?)?
            }
            Self::Valid { lease } => serde_json::to_value(coordinator.valid(&lease).await?)?,
            Self::Reserve {
                account,
                attempt_id,
                order,
            } => serde_json::to_value(risk.reserve(&account, &attempt_id, &order).await?)?,
            Self::ReserveReplacement {
                account,
                attempt_id,
                order,
                replaces,
            } => serde_json::to_value(
                risk.reserve_replacement(&account, &attempt_id, &order, &replaces)
                    .await?,
            )?,
            Self::Revalidate {
                account,
                attempt_id,
                order,
            } => serde_json::to_value(risk.revalidate(&account, &attempt_id, &order).await?)?,
            Self::ReleaseRisk { attempt_id } => {
                serde_json::to_value(risk.release(&attempt_id).await?)?
            }
            Self::CheckRisk {
                account,
                order,
                replaces,
            } => serde_json::to_value(risk.check(&account, &order, replaces.as_deref()).await?)?,
            Self::ObserveBaseline { account } => {
                serde_json::to_value(risk.observe_baseline(&account).await?)?
            }
            Self::Screen { .. } => Value::Null,
        };
        Ok(value)
    }
}
#[derive(Clone)]
pub struct RemoteBackend {
    endpoint: reqwest::Url,
    http: reqwest::Client,
    token: Arc<parking_lot::RwLock<SecretString>>,
}
impl std::fmt::Debug for RemoteBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RemoteBackend { credentials: [REDACTED] }")
    }
}
fn bearer_header(token: &SecretString) -> Result<reqwest::header::HeaderValue> {
    let exposed = token.expose_secret();
    if exposed.trim().is_empty() {
        return Err(Error::Config("Invalid service credential".into()));
    }
    let bearer = zeroize::Zeroizing::new(format!("Bearer {exposed}"));
    let mut authorization = reqwest::header::HeaderValue::from_str(&bearer)
        .map_err(|_| Error::Config("Invalid service credential".into()))?;
    authorization.set_sensitive(true);
    Ok(authorization)
}

fn remote_transport_error(err: reqwest::Error) -> Error {
    let status = if err.is_timeout() {
        reqwest::StatusCode::GATEWAY_TIMEOUT
    } else {
        err.status().unwrap_or(reqwest::StatusCode::BAD_GATEWAY)
    };
    Error::Remote {
        status,
        message: format!("remote backend transport error: {err}"),
    }
}

impl RemoteBackend {
    /// Endpoint is the full /v1/backend URL. HTTP is allowed only on loopback.
    pub fn new(endpoint: &str, token: SecretString) -> Result<Self> {
        let endpoint = secure_endpoint(endpoint)?;
        let _ = bearer_header(&token)?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(30))
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::Config(format!("Failed to build backend HTTP client: {e}")))?;
        Ok(Self {
            endpoint,
            http,
            token: Arc::new(parking_lot::RwLock::new(token)),
        })
    }
    /// Rotate short-lived service credentials without rebuilding callers.
    pub fn set_access_token(&self, token: SecretString) {
        *self.token.write() = token;
    }
    pub async fn call<T: DeserializeOwned>(&self, request: &BackendRequest) -> Result<T> {
        self.post(request).await
    }
    pub async fn post<T: DeserializeOwned>(&self, request: &impl Serialize) -> Result<T> {
        let token = self.token.read().clone();
        let authorization = bearer_header(&token)?;
        let body = serde_json::to_vec(request)?;
        if body.len() > 8 * 1024 * 1024 {
            return Err(Error::InvalidParameter(
                "Backend request exceeds limit".into(),
            ));
        }
        // Mutations are never retried. A lost reply requires reading durable state.
        let response = self
            .http
            .post(self.endpoint.clone())
            .header(reqwest::header::AUTHORIZATION, authorization)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(remote_transport_error)?;
        let status = response.status();
        if !status.is_success() {
            let body = bounded_body(response, REJECTION_BODY_LIMIT)
                .await
                .unwrap_or_default();
            return Err(remote_rejection(status, &body));
        }
        let bytes = bounded_body(response, 8 * 1024 * 1024).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}
/// Rejections are small; anything larger is not an envelope we would trust.
const REJECTION_BODY_LIMIT: usize = 64 * 1024;
const REJECTION_MESSAGE_LIMIT: usize = 256;
/// Authority replies carry an [`ErrorEnvelope`] when the SDK on the far side
/// produced the failure, so trading-control errors keep their type across the
/// wire. Kinds describing the authority's own transport or broker session are
/// re-homed under [`Error::Remote`]: a worker must never mistake them for its
/// own session (a relayed 401 must not trigger a local token refresh).
fn remote_rejection(status: reqwest::StatusCode, body: &[u8]) -> Error {
    if let Ok(envelope) = serde_json::from_slice::<ErrorEnvelope>(body) {
        return match envelope.kind {
            ErrorKind::Http
            | ErrorKind::Api
            | ErrorKind::Broker
            | ErrorKind::Auth
            | ErrorKind::Network
            | ErrorKind::RateLimit
            | ErrorKind::Timeout
            | ErrorKind::CircuitOpen
            | ErrorKind::WebSocket
            | ErrorKind::Stream
            | ErrorKind::ConnectionClosed
            | ErrorKind::Subscription
            | ErrorKind::UrlParse => Error::Remote {
                status,
                message: if envelope.message.is_empty() {
                    format!("authority reported {}", envelope.kind)
                } else {
                    envelope.message
                },
            },
            _ => Error::from(envelope),
        };
    }
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| value.get("error")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| {
            String::from_utf8_lossy(body)
                .trim()
                .chars()
                .take(REJECTION_MESSAGE_LIMIT)
                .collect()
        });
    Error::Remote {
        status,
        message: if message.is_empty() {
            status
                .canonical_reason()
                .unwrap_or("no response body")
                .to_owned()
        } else {
            message
        },
    }
}
pub fn secure_endpoint(endpoint: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(endpoint)
        .map_err(|_| Error::Config("Invalid service endpoint".into()))?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "::1"));
    if (url.scheme() != "https" && !(url.scheme() == "http" && local))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::Config(
            "Service endpoint requires HTTPS, no userinfo/query/fragment; \
             HTTP loopback is allowed for tests"
                .into(),
        ));
    }
    Ok(url)
}
pub async fn bounded_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    if response.content_length() > Some(limit as u64) {
        return Err(Error::Storage("Service response exceeds limit".into()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(remote_transport_error)? {
        if body.len() + chunk.len() > limit {
            return Err(Error::Storage("Service response exceeds limit".into()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
#[async_trait::async_trait]
impl ExecutionStore for RemoteBackend {
    async fn begin_once(
        &self,
        account: &str,
        operation: &str,
        request: Value,
        dedup_key: Option<String>,
    ) -> Result<String> {
        self.call(&BackendRequest::Begin {
            account: account.to_owned(),
            operation: operation.to_owned(),
            request,
            dedup_key,
        })
        .await
    }
    async fn finish(&self, id: &str, outcome: SubmissionOutcome) -> Result<()> {
        self.call(&BackendRequest::Finish {
            id: id.to_owned(),
            outcome,
        })
        .await
    }
    async fn arm(&self, id: &str) -> Result<()> {
        self.call(&BackendRequest::Arm { id: id.to_owned() }).await
    }
    async fn records(&self) -> Result<Vec<SubmissionRecord>> {
        self.call(&BackendRequest::Records).await
    }
    async fn unresolved_records(&self, account: &str) -> Result<Vec<SubmissionRecord>> {
        self.call(&BackendRequest::UnresolvedRecords {
            account: account.to_owned(),
        })
        .await
    }
    async fn submission_by_tag(
        &self,
        account: &str,
        tag: &str,
    ) -> Result<Option<SubmissionRecord>> {
        self.call(&BackendRequest::SubmissionByTag {
            account: account.to_owned(),
            tag: tag.to_owned(),
        })
        .await
    }
    async fn tag_spent(&self, account: &str, tag: &str) -> Result<bool> {
        self.call(&BackendRequest::TagSpent {
            account: account.to_owned(),
            tag: tag.to_owned(),
        })
        .await
    }
    async fn forget_placeholder(&self, account: &str, order_id: &str) -> Result<bool> {
        self.call(&BackendRequest::ForgetPlaceholder {
            account: account.to_owned(),
            order_id: order_id.to_owned(),
        })
        .await
    }
    async fn invalidate_account(&self, account: &str, generation: u64) -> Result<()> {
        self.call(&BackendRequest::Invalidate {
            account: account.to_owned(),
            generation,
        })
        .await
    }
    async fn account_state(&self, account: &str) -> Result<Option<AccountState>> {
        self.call(&BackendRequest::Account {
            account: account.to_owned(),
        })
        .await
    }
    async fn reconcile_snapshot(
        &self,
        account: &str,
        generation: u64,
        started_at: i64,
        snapshot: Value,
        orders: Vec<Value>,
    ) -> Result<ReconciliationReport> {
        self.call(&BackendRequest::Reconcile {
            account: account.to_owned(),
            generation,
            started_at,
            snapshot,
            orders,
        })
        .await
    }
    async fn audit_page(&self, after: i64, limit: u32) -> Result<Vec<AuditEvent>> {
        self.call(&BackendRequest::Audit { after, limit }).await
    }
    async fn verify_audit(&self) -> Result<crate::audit_chain::AuditChainReport> {
        self.call(&BackendRequest::VerifyAudit).await
    }
    async fn healthcheck(&self) -> Result<()> {
        self.call(&BackendRequest::Health).await
    }
    async fn pending_count(&self) -> Result<usize> {
        self.call(&BackendRequest::Pending).await
    }
    async fn pending_count_for(&self, accounts: &[String]) -> Result<usize> {
        let request = BackendRequest::PendingFor {
            accounts: accounts.to_vec(),
        };
        match self.call(&request).await {
            Ok(count) => Ok(count),
            // An authority older than this operation refuses it with 400/501
            // (or 422 "unknown variant" from serde/axum). Never fall back on
            // auth, timeout, StateBusy, or server failures.
            Err(Error::Remote { status, message })
                if matches!(
                    status,
                    reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::NOT_IMPLEMENTED
                ) || (status == reqwest::StatusCode::UNPROCESSABLE_ENTITY
                    && message.to_ascii_lowercase().contains("unknown variant")) =>
            {
                self.pending_count().await
            }
            Err(error) => Err(error),
        }
    }
    async fn reconciliation_targets(&self, account: &str) -> Result<Vec<String>> {
        self.call(&BackendRequest::Targets {
            account: account.to_owned(),
        })
        .await
    }
    async fn track_order(&self, account: &str, order_id: &str) -> Result<()> {
        self.call(&BackendRequest::Track {
            account: account.to_owned(),
            order_id: order_id.to_owned(),
        })
        .await
    }
    async fn record_order(&self, account: &str, order: Value) -> Result<()> {
        self.call(&BackendRequest::RecordOrder {
            account: account.to_owned(),
            order,
        })
        .await
    }
    async fn operator_halt(&self) -> Result<Option<String>> {
        self.call(&BackendRequest::Halt).await
    }
    async fn set_operator_halt(&self, reason: Option<String>, operator: &str) -> Result<()> {
        self.call(&BackendRequest::SetHalt {
            reason,
            operator: operator.to_owned(),
        })
        .await
    }
}
#[async_trait::async_trait]
impl Coordinator for RemoteBackend {
    async fn quota(&self, key: &str, rps: u32, burst: u32) -> Result<Duration> {
        self.call(&BackendRequest::Quota {
            key: key.to_owned(),
            rps,
            burst,
        })
        .await
    }
    async fn acquire(&self, resource: &str, owner: &str, ttl: Duration) -> Result<Lease> {
        self.call(&BackendRequest::Acquire {
            resource: resource.to_owned(),
            owner: owner.to_owned(),
            ttl,
        })
        .await
    }
    async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<Lease> {
        self.call(&BackendRequest::Renew {
            lease: lease.clone(),
            ttl,
        })
        .await
    }
    async fn release(&self, lease: &Lease) -> Result<()> {
        self.call(&BackendRequest::ReleaseLease {
            lease: lease.clone(),
        })
        .await
    }
    async fn valid(&self, lease: &Lease) -> Result<bool> {
        self.call(&BackendRequest::Valid {
            lease: lease.clone(),
        })
        .await
    }
}
#[async_trait::async_trait]
impl RiskProvider for RemoteBackend {
    async fn screen(
        &self,
        account: &str,
        order: &OrderRequest,
        _market: &SchwabClient,
    ) -> Result<()> {
        self.call(&BackendRequest::Screen {
            account: account.to_owned(),
            order: Box::new(order.clone()),
        })
        .await
    }
    async fn revalidate_fenced(
        &self,
        account: &str,
        attempt_id: &str,
        order: &OrderRequest,
        lease: &Lease,
    ) -> Result<()> {
        self.call(&BackendRequest::RevalidateFenced {
            account: account.into(),
            attempt_id: attempt_id.into(),
            order: order.clone(),
            lease: lease.clone(),
        })
        .await
    }
    async fn reserve(&self, account: &str, attempt_id: &str, order: &OrderRequest) -> Result<()> {
        self.call(&BackendRequest::Reserve {
            account: account.to_owned(),
            attempt_id: attempt_id.to_owned(),
            order: order.clone(),
        })
        .await
    }
    async fn reserve_replacement(
        &self,
        account: &str,
        attempt_id: &str,
        order: &OrderRequest,
        replaces: &str,
    ) -> Result<()> {
        self.call(&BackendRequest::ReserveReplacement {
            account: account.to_owned(),
            attempt_id: attempt_id.to_owned(),
            order: order.clone(),
            replaces: replaces.to_owned(),
        })
        .await
    }
    async fn revalidate(
        &self,
        account: &str,
        attempt_id: &str,
        order: &OrderRequest,
    ) -> Result<()> {
        self.call(&BackendRequest::Revalidate {
            account: account.to_owned(),
            attempt_id: attempt_id.to_owned(),
            order: order.clone(),
        })
        .await
    }
    async fn check(
        &self,
        account: &str,
        order: &OrderRequest,
        replaces: Option<&str>,
    ) -> Result<()> {
        self.call(&BackendRequest::CheckRisk {
            account: account.to_owned(),
            order: order.clone(),
            replaces: replaces.map(str::to_owned),
        })
        .await
    }
    async fn release(&self, attempt_id: &str) -> Result<()> {
        self.call(&BackendRequest::ReleaseRisk {
            attempt_id: attempt_id.to_owned(),
        })
        .await
    }
    /// The authority's limits are not visible here; record transfers for
    /// every account, since one with a daily-loss cap needs them.
    fn needs_day_transfers(&self, _account: &str) -> bool {
        true
    }
    async fn observe_baseline(&self, account: &str) -> Result<()> {
        self.call(&BackendRequest::ObserveBaseline {
            account: account.to_owned(),
        })
        .await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    #[test]
    fn envelopes_recover_typed_errors_and_rehome_transport_kinds() {
        let halted =
            serde_json::to_vec(&ErrorEnvelope::from(&Error::Halted("review".into()))).unwrap();
        assert!(matches!(
            remote_rejection(StatusCode::LOCKED, &halted),
            Error::Halted(reason) if reason == "review"
        ));
        let relayed_401 = serde_json::to_vec(&ErrorEnvelope::from(&Error::Http {
            status: StatusCode::UNAUTHORIZED,
            message: "upstream".into(),
        }))
        .unwrap();
        let error = remote_rejection(StatusCode::BAD_GATEWAY, &relayed_401);
        let Error::Remote { status, message } = &error else {
            panic!("relayed transport errors must be re-homed under Remote");
        };
        assert_eq!(*status, StatusCode::BAD_GATEWAY);
        assert_eq!(message, "HTTP request failed with status 401 Unauthorized");
        assert_eq!(error.http_status(), None, "must not trigger token refresh");
    }

    #[test]
    fn opaque_and_malformed_bodies_become_remote_errors() {
        let Error::Remote { status, message } =
            remote_rejection(StatusCode::FORBIDDEN, br#"{"error":"denied"}"#)
        else {
            panic!("opaque bodies must become Remote");
        };
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(message, "denied");
        let long = vec![b'x'; 1000];
        assert!(matches!(
            remote_rejection(StatusCode::BAD_GATEWAY, &long),
            Error::Remote { message, .. } if message.len() == REJECTION_MESSAGE_LIMIT
        ));
        assert!(matches!(
            remote_rejection(StatusCode::SERVICE_UNAVAILABLE, b"  "),
            Error::Remote { message, .. } if message == "Service Unavailable"
        ));
        assert!(remote_rejection(StatusCode::SERVICE_UNAVAILABLE, b"").is_retryable());
        assert!(!remote_rejection(StatusCode::CONFLICT, b"").is_retryable());
    }

    #[tokio::test]
    async fn pending_count_for_only_falls_back_on_unsupported_operation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn serve_sequence(responses: Vec<(u16, String)>) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                for (status, body) in responses {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let reply = format!(
                        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                }
            });
            format!("http://{addr}/v1/backend")
        }

        // 422 unknown variant falls back to pending_count().
        let url = serve_sequence(vec![
            (
                422,
                r#"{"error":"unknown variant `pending_for`"}"#.to_owned(),
            ),
            (200, "3".to_owned()),
        ])
        .await;
        let backend = RemoteBackend::new(&url, "t".repeat(32).into()).unwrap();
        assert_eq!(backend.pending_count_for(&["A".into()]).await.unwrap(), 3);

        // 400 and 501 fall back to pending_count().
        for code in [400, 501] {
            let url = serve_sequence(vec![
                (code, r#"{"error":"unsupported"}"#.to_owned()),
                (200, "2".to_owned()),
            ])
            .await;
            let backend = RemoteBackend::new(&url, "t".repeat(32).into()).unwrap();
            assert_eq!(backend.pending_count_for(&["A".into()]).await.unwrap(), 2);
        }

        // 401 and 503 (StateBusy) MUST NOT fall back.
        let url = serve_sequence(vec![(401, r#"{"error":"denied"}"#.to_owned())]).await;
        let backend = RemoteBackend::new(&url, "t".repeat(32).into()).unwrap();
        assert!(matches!(
            backend.pending_count_for(&["A".into()]).await,
            Err(Error::Remote { status, .. }) if status == StatusCode::UNAUTHORIZED
        ));

        let busy =
            serde_json::to_string(&ErrorEnvelope::from(&Error::StateBusy("busy".into()))).unwrap();
        let url = serve_sequence(vec![(503, busy)]).await;
        let backend = RemoteBackend::new(&url, "t".repeat(32).into()).unwrap();
        assert!(matches!(
            backend.pending_count_for(&["A".into()]).await,
            Err(Error::StateBusy(_))
        ));
    }

    #[test]
    fn remote_backend_rejects_blank_or_invalid_tokens() {
        assert!(RemoteBackend::new("https://example.com/v1/backend", "".into()).is_err());
        assert!(RemoteBackend::new("https://example.com/v1/backend", "   ".into()).is_err());
        assert!(RemoteBackend::new("https://example.com/v1/backend", "bad\ntoken".into()).is_err());
    }

    #[test]
    fn remote_rejection_rehomes_rate_limit_timeout_and_circuit_open() {
        for err in [
            Error::RateLimit { retry_after: 10 },
            Error::timeout(5),
            Error::CircuitOpen,
        ] {
            let body = serde_json::to_vec(&ErrorEnvelope::from(&err)).unwrap();
            let mapped = remote_rejection(StatusCode::SERVICE_UNAVAILABLE, &body);
            assert!(
                matches!(
                    mapped,
                    Error::Remote {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                        ..
                    }
                ),
                "expected Error::Remote, got {mapped:?}"
            );
        }
    }

    #[tokio::test]
    async fn transport_errors_map_to_remote_and_bounded_body_checks_content_length() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let backend =
            RemoteBackend::new(&format!("http://{addr}/v1/backend"), "t".repeat(32).into())
                .unwrap();
        let err = backend.pending_count().await.unwrap_err();
        assert!(
            matches!(err, Error::Remote { .. }),
            "transport failure must map to Error::Remote, got {err:?}"
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
        assert!(matches!(
            bounded_body(resp, 1024).await,
            Err(Error::Storage(_))
        ));
    }

    #[tokio::test]
    async fn set_halt_rejects_blank_operator_and_screen_dispatches() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let db = crate::storage::StateDatabase::new(dir.path().join("state.sqlite3"));
        let journal = crate::execution::OrderJournal::new(db.path().to_owned());
        struct ScreenRisk(AtomicBool);
        #[async_trait::async_trait]
        impl RiskProvider for ScreenRisk {
            async fn screen(&self, _: &str, _: &OrderRequest, _: &SchwabClient) -> Result<()> {
                self.0.store(true, Ordering::SeqCst);
                Ok(())
            }
            async fn reserve(&self, _: &str, _: &str, _: &OrderRequest) -> Result<()> {
                Ok(())
            }
            async fn revalidate(&self, _: &str, _: &str, _: &OrderRequest) -> Result<()> {
                Ok(())
            }
            async fn release(&self, _: &str) -> Result<()> {
                Ok(())
            }
        }
        let risk = ScreenRisk(AtomicBool::new(false));
        let req = BackendRequest::SetHalt {
            reason: Some("halt".into()),
            operator: "   ".into(),
        };
        assert!(matches!(
            req.execute(&journal, &db, &risk).await,
            Err(Error::InvalidParameter(_))
        ));
        let order: OrderRequest = serde_json::from_value(serde_json::json!({
            "orderStrategyType": "SINGLE",
            "orderType": "MARKET",
            "session": "NORMAL",
            "duration": "DAY",
            "orderLegCollection": [{
                "instruction": "BUY",
                "quantity": 1,
                "instrument": { "symbol": "AAPL", "assetType": "EQUITY" }
            }]
        }))
        .unwrap();
        let screen_req = BackendRequest::Screen {
            account: "A".into(),
            order: Box::new(order),
        };
        let val = screen_req.execute(&journal, &db, &risk).await.unwrap();
        assert_eq!(val, Value::Null);
        let round_trip: BackendRequest = serde_json::from_value(serde_json::json!({
            "operation": "screen",
            "arguments": {
                "account": "A",
                "order": {
                    "orderStrategyType": "SINGLE",
                    "orderType": "MARKET",
                    "session": "NORMAL",
                    "duration": "DAY",
                    "orderLegCollection": [{
                        "instruction": "BUY",
                        "quantity": 1,
                        "instrument": { "symbol": "AAPL", "assetType": "EQUITY" }
                    }]
                }
            }
        }))
        .unwrap();
        assert!(matches!(round_trip, BackendRequest::Screen { .. }));
    }
}
