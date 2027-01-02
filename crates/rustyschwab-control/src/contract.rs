//! Transport-agnostic tool result contract shared by the policy layer,
//! operator console, and MCP server.
//!
//! A failure carries `code` (a closed vocabulary), `retryable`, `disposition`,
//! `message`, and optional `attemptId` / `intentDigest`. Upstream detail
//! crosses this boundary only when it is addressed to the caller: SDK
//! guardrail messages and Schwab's own 4xx rejection text (redacted of
//! account numbers in prose). Anything else is logged under a reference id
//! and replaced with an opaque message.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The largest response a tool returns, in bytes: a larger one is refused
/// as `response_too_large` rather than clipped, under every transport's
/// message limit (the HTTP transport's default request bound is the same
/// mebibyte).
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Where a successful response's `data` came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    SchwabRest,
    StreamCache,
    /// The paper venue: simulated accounts, orders, fills and its own quotes.
    Paper,
    Local,
}

/// Closed failure vocabulary: every failure carries exactly one of these
/// codes. It grows by adding a variant, never by overloading one, so match
/// it with a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FailureCode {
    /// The arguments are malformed or violate a static rule; change them.
    InvalidArguments,
    /// The referenced order, account or instrument does not exist.
    NotFound,
    /// Policy forbids the call for this principal or server; do not retry.
    NotPermitted,
    /// The intent is valid but needs an operator's approval of its digest.
    ApprovalRequired,
    /// The identical intent was already submitted; inspect it before deciding.
    DuplicateIntent,
    /// A risk limit rejected the order; a smaller or bounded order may pass.
    RiskDenied,
    /// An operator halt is active; only the operator can clear it.
    Halted,
    /// A dependency is temporarily unavailable; nothing reached the broker.
    Unavailable,
    /// The request budget is exhausted; wait and retry.
    RateLimited,
    /// The call timed out before anything was sent.
    Timeout,
    /// The call was called off before anything was sent: its client
    /// cancelled it, or its session ended.
    Cancelled,
    /// A submission may have reached the broker; reconcile, never resubmit.
    ReconciliationRequired,
    /// The response exceeds the message budget; narrow the request.
    ResponseTooLarge,
    /// An unexpected server-side failure, logged under `message`'s reference.
    Internal,
}

/// The model's next move after a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Change the arguments and call again.
    FixArguments,
    /// Wait, then repeat the same call; nothing was sent.
    RetryLater,
    /// Read current state (`get_order_status`, `get_account_orders`) before
    /// deciding anything; do not resubmit blindly.
    Reconcile,
    /// Blocked by operator control; the model cannot clear it.
    AskOperator,
    /// Forbidden by policy; do not retry.
    NotPermitted,
}

/// The wire spelling (`risk_denied`), so logs and audit evidence read as
/// the contract does.
impl std::fmt::Display for FailureCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match serde_json::to_value(self) {
            Ok(Value::String(name)) => f.write_str(&name),
            _ => write!(f, "{self:?}"),
        }
    }
}

impl std::str::FromStr for FailureCode {
    type Err = ();
    fn from_str(name: &str) -> Result<Self, ()> {
        serde_json::from_value(Value::String(name.to_owned())).map_err(|_| ())
    }
}

impl FailureCode {
    /// Default disposition; `Auth` failures override it to `AskOperator`.
    fn disposition(self) -> Disposition {
        match self {
            Self::InvalidArguments | Self::NotFound | Self::RiskDenied | Self::ResponseTooLarge => {
                Disposition::FixArguments
            }
            Self::NotPermitted => Disposition::NotPermitted,
            Self::ApprovalRequired | Self::Halted | Self::Internal => Disposition::AskOperator,
            Self::DuplicateIntent | Self::ReconciliationRequired => Disposition::Reconcile,
            Self::Unavailable | Self::RateLimited | Self::Timeout | Self::Cancelled => {
                Disposition::RetryLater
            }
        }
    }
    fn retryable(self) -> bool {
        matches!(
            self,
            Self::Unavailable | Self::RateLimited | Self::Timeout | Self::Cancelled
        )
    }
    /// A submission refused with this code never reached the broker, and the
    /// same intent may succeed later, so it gives back the one-use approval
    /// it consumed. (A submission that may have been sent is always
    /// `reconciliation_required`.)
    pub fn keeps_approval(self) -> bool {
        self.retryable() || matches!(self, Self::Halted | Self::RiskDenied)
    }
}

/// [`FailureCode::keeps_approval`] for an SDK error, as the authority sees it.
pub fn refusal_keeps_approval(kind: rustyschwab::ErrorKind) -> bool {
    use rustyschwab::ErrorKind;
    matches!(
        kind,
        ErrorKind::Halted
            | ErrorKind::Suspended
            | ErrorKind::RiskDenied
            | ErrorKind::BaselineStale
            | ErrorKind::CircuitOpen
            | ErrorKind::OwnershipLost
            | ErrorKind::LeaseBusy
            | ErrorKind::StateBusy
            | ErrorKind::Auth
            | ErrorKind::RateLimit
            | ErrorKind::Timeout
    )
}

/// A failure the model can act on. Build with the code constructors so
/// `retryable` and `disposition` stay consistent with `code`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolFailure {
    pub code: FailureCode,
    pub retryable: bool,
    pub disposition: Disposition,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intent_digest: Option<String>,
}

impl ToolFailure {
    pub fn new(code: FailureCode, message: impl Into<String>) -> Self {
        Self {
            code,
            retryable: code.retryable(),
            disposition: code.disposition(),
            message: message.into(),
            attempt_id: None,
            intent_digest: None,
        }
    }
    pub fn invalid_arguments(message: impl Into<String>) -> Self {
        Self::new(FailureCode::InvalidArguments, message)
    }
    pub fn not_permitted(message: impl Into<String>) -> Self {
        Self::new(FailureCode::NotPermitted, message)
    }
    /// Log the cause under a fresh reference id and return an opaque failure.
    pub fn internal(context: &'static str, cause: impl std::fmt::Display) -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        tracing::warn!(error_id = %id, %cause, "{context}");
        Self::new(FailureCode::Internal, format!("{context}; reference {id}"))
    }
    /// No Schwab session: `unavailable`, but only the operator can re-run
    /// OAuth, so it is not retryable and the disposition is `ask_operator`.
    pub fn unauthenticated(message: impl Into<String>) -> Self {
        let mut failure = Self::new(FailureCode::Unavailable, message);
        failure.retryable = false;
        failure.disposition = Disposition::AskOperator;
        failure
    }
    pub fn with_attempt(mut self, attempt_id: impl Into<String>) -> Self {
        self.attempt_id = Some(attempt_id.into());
        self
    }
    pub fn with_intent(mut self, digest: impl Into<String>) -> Self {
        self.intent_digest = Some(digest.into());
        self
    }
}

impl From<rustyschwab::Error> for ToolFailure {
    fn from(e: rustyschwab::Error) -> Self {
        use rustyschwab::{Error, ErrorKind};
        match &e {
            Error::SubmissionUnknown { attempt_id, .. }
            | Error::ReconciliationRequired { attempt_id } => {
                return Self::new(
                    FailureCode::ReconciliationRequired,
                    "Submission outcome is unknown; do not resubmit. Reconcile the order \
                     state, or ask the operator to.",
                )
                .with_attempt(attempt_id);
            }
            Error::Broker {
                status, details, ..
            } if status.is_client_error() => {
                let code = match status.as_u16() {
                    404 => FailureCode::NotFound,
                    401 | 403 => FailureCode::NotPermitted,
                    429 => FailureCode::RateLimited,
                    _ => FailureCode::InvalidArguments,
                };
                let reasons: Vec<String> = details
                    .iter()
                    .take(8)
                    .map(ToString::to_string)
                    .filter(|text| !text.is_empty())
                    .collect();
                let mut message = format!("Schwab rejected the request (HTTP {status})");
                if !reasons.is_empty() {
                    message.push_str(": ");
                    // Schwab's prose is not redacted like its structured
                    // payloads; mask anything shaped like an account number.
                    let reasons = crate::redact::mask_accounts_in_text(&reasons.join("; "));
                    message.push_str(&truncate(&reasons, 1024));
                }
                return Self::new(code, message);
            }
            Error::Auth(_) => {
                let logged = Self::internal("Schwab session is not authenticated", &e);
                return Self::unauthenticated(logged.message);
            }
            Error::Validation(invalid) => return Self::from(invalid.clone()),
            _ => {}
        }
        match e.kind() {
            ErrorKind::InvalidParameter => Self::invalid_arguments(e.to_string()),
            ErrorKind::Duplicate => Self::new(
                FailureCode::DuplicateIntent,
                format!(
                    "{e}. Inspect the existing order before deciding; to submit it again \
                         deliberately, change the order or set a distinct `tag`."
                ),
            ),
            ErrorKind::RiskDenied => Self::new(FailureCode::RiskDenied, e.to_string()),
            ErrorKind::ApprovalInvalid => Self::new(FailureCode::ApprovalRequired, e.to_string()),
            ErrorKind::Halted => Self::new(FailureCode::Halted, e.to_string()),
            ErrorKind::BaselineStale
            | ErrorKind::Suspended
            | ErrorKind::CircuitOpen
            | ErrorKind::OwnershipLost
            | ErrorKind::LeaseBusy
            | ErrorKind::StateBusy => Self::new(FailureCode::Unavailable, e.to_string()),
            ErrorKind::RateLimit => Self::new(FailureCode::RateLimited, e.to_string()),
            ErrorKind::Timeout => Self::new(FailureCode::Timeout, e.to_string()),
            _ if e.is_retryable() => {
                let mut failure = Self::internal("Schwab is temporarily unavailable", &e);
                failure.code = FailureCode::Unavailable;
                failure.retryable = true;
                failure.disposition = Disposition::RetryLater;
                failure
            }
            _ => Self::internal("Schwab API operation failed", &e),
        }
    }
}

/// A request that failed its own validation: change the named field.
impl From<rustyschwab_types::ValidationError> for ToolFailure {
    fn from(e: rustyschwab_types::ValidationError) -> Self {
        match e.field() {
            Some(field) => Self::invalid_arguments(format!("{e} (field `{field}`)")),
            None => Self::invalid_arguments(e.to_string()),
        }
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispositions_and_retryability_follow_the_code() {
        let f = ToolFailure::new(FailureCode::RateLimited, "slow down");
        assert!(f.retryable);
        assert_eq!(f.disposition, Disposition::RetryLater);
        let f = ToolFailure::from(rustyschwab::Error::SubmissionUnknown {
            attempt_id: "a1".into(),
            source: Box::new(rustyschwab::Error::ConnectionClosed),
        });
        assert_eq!(f.code, FailureCode::ReconciliationRequired);
        assert!(!f.retryable);
        assert_eq!(f.disposition, Disposition::Reconcile);
        assert_eq!(f.attempt_id.as_deref(), Some("a1"));
        let f = ToolFailure::from(rustyschwab::Error::Duplicate("Order tag reused".into()));
        assert_eq!(f.code, FailureCode::DuplicateIntent);
        assert_eq!(f.disposition, Disposition::Reconcile);
    }

    #[test]
    fn upstream_messages_are_not_exposed_to_tools() {
        let error = ToolFailure::from(rustyschwab::Error::Unknown(
            "secret-token-abc account-12345 /private/username".into(),
        ));
        assert_eq!(error.code, FailureCode::Internal);
        for marker in ["secret-token-abc", "account-12345", "/private/username"] {
            assert!(!error.message.contains(marker));
        }
        let auth = ToolFailure::from(rustyschwab::Error::Auth(
            rustyschwab::error::AuthError::TokenExpired,
        ));
        assert_eq!(auth.code, FailureCode::Unavailable);
        assert_eq!(auth.disposition, Disposition::AskOperator);
        assert!(!auth.retryable);
    }

    #[test]
    fn a_busy_state_file_is_unavailable_and_keeps_the_approval() {
        let busy = rustyschwab::Error::StateBusy("the write turn did not come in time".into());
        assert!(refusal_keeps_approval(busy.kind()));
        let failure = ToolFailure::from(busy);
        assert_eq!(failure.code, FailureCode::Unavailable);
        assert!(failure.retryable);
        assert!(
            failure.message.contains("write turn"),
            "{}",
            failure.message
        );
    }
}
