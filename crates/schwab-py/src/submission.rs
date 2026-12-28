//! What an order submission hands back to Python.
//!
//! The SDK's `OrderSubmitResponse` carries the order ID only. The journal
//! attempt that produced it is what a caller needs to reconcile an order
//! later, and it is what `SubmissionUnknown` names when an acknowledgement is
//! lost, so a success reports it too. The attempt is found by the order's
//! tag: the binding assigns one when the caller gave none, exactly as the
//! SDK would, so it can tell its own journal record from a concurrent one.

use crate::errors::Failure;
use rustyschwab::SchwabClient;
use rustyschwab::types::trading::{OrderRequest, OrderSubmitResponse};
use serde::Serialize;
use serde_json::Value;
use std::future::Future;
use std::time::Duration;

/// The outcome of a place or replace that reached an accepting answer.
#[derive(Debug, Clone, Serialize)]
pub struct Submitted {
    /// Schwab's (or the paper venue's) ID for the new order. `None` when
    /// Schwab accepted the order but sent no `Location` header.
    pub order_id: Option<String>,
    /// The `Location` header value, when there was one.
    pub location: Option<String>,
    /// The execution-journal attempt for this submission, when it can be found.
    pub attempt_id: Option<String>,
    /// The order's tag, assigned here if the request had none.
    pub tag: String,
}

/// `order` with a tag: its own, or a fresh `rs-<uuid>` as the SDK assigns.
pub fn tagged(mut order: OrderRequest) -> (OrderRequest, String) {
    let tag = order
        .tag
        .get_or_insert_with(|| format!("rs-{}", uuid::Uuid::new_v4()))
        .clone();
    (order, tag)
}

/// Milliseconds since the epoch, early by a second so a clock step between
/// this call and the journal's own timestamp cannot hide the record.
pub fn journal_window_start() -> i64 {
    jiff::Timestamp::now().as_millisecond() - 1_000
}

/// Bound the diagnostic journal lookup so a stalled store cannot hold up an
/// order response or timeout error.
const LIVE_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);

/// The journal attempt that sent `tag` as `operation` on `account`.
///
/// A failed or timed-out lookup is `None`: the order was accepted, and that
/// must not turn into an error because a diagnostic read failed or stalled.
pub async fn live_attempt(
    sdk: &SchwabClient,
    account: &str,
    operation: &str,
    tag: &str,
    since_ms: i64,
) -> Option<String> {
    let records = tokio::time::timeout(
        LIVE_ATTEMPT_TIMEOUT,
        sdk.order_journal().records_since(account, since_ms),
    )
    .await
    .ok()?
    .ok()?;
    records
        .into_iter()
        .rev()
        .find(|record| {
            record.operation == operation
                && record.request.get("tag").and_then(Value::as_str) == Some(tag)
        })
        .map(|record| record.attempt_id)
}

impl Submitted {
    pub fn new(response: OrderSubmitResponse, tag: String, attempt_id: Option<String>) -> Self {
        Self {
            order_id: response.order_id,
            location: response.location,
            attempt_id,
            tag,
        }
    }
}

/// `seconds` as the bound on a submission's answer: positive and finite.
pub fn answer_timeout(seconds: Option<f64>) -> Result<Option<Duration>, Failure> {
    seconds
        .map(|seconds| {
            Duration::try_from_secs_f64(seconds)
                .ok()
                .filter(|limit| !limit.is_zero())
                .ok_or_else(|| {
                    Failure::field("timeout", "timeout must be a positive number of seconds")
                })
        })
        .transpose()
}

/// Await `submission`, the `operation` (`place_order` or `replace_order`) of
/// the order tagged `tag` on `account`, as Python sees it.
///
/// A failure carries the tag. With a `timeout`, an answer that has not come
/// by then is [`Failure::Unanswered`]: the submission is not cancelled (the
/// SDK runs it on its own task, journaled), so its outcome is unknown, and
/// the caller gets the tag to find it by instead of a bare timeout.
pub async fn settle(
    sdk: &SchwabClient,
    account: &str,
    operation: &str,
    tag: String,
    timeout: Option<Duration>,
    submission: impl Future<Output = rustyschwab::Result<OrderSubmitResponse>>,
) -> Result<Submitted, Failure> {
    let since = journal_window_start();
    let answer = match timeout {
        None => submission.await,
        Some(after) => match tokio::time::timeout(after, submission).await {
            Ok(answer) => answer,
            Err(_) => {
                let attempt_id = live_attempt(sdk, account, operation, &tag, since).await;
                return Err(Failure::Unanswered {
                    tag,
                    attempt_id,
                    after,
                });
            }
        },
    };
    match answer {
        Ok(response) => {
            let attempt = live_attempt(sdk, account, operation, &tag, since).await;
            Ok(Submitted::new(response, tag, attempt))
        }
        Err(error) => Err(Failure::Submission {
            tag,
            failure: Box::new(error.into()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_timeout_is_a_positive_number_of_seconds() {
        assert_eq!(answer_timeout(None).unwrap(), None);
        assert_eq!(
            answer_timeout(Some(1.5)).unwrap(),
            Some(Duration::from_millis(1500))
        );
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(answer_timeout(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_existing_tag_is_kept_and_a_missing_one_assigned() {
        let (order, tag) = tagged(OrderRequest {
            tag: Some("mine".into()),
            ..OrderRequest::default()
        });
        assert_eq!(tag, "mine");
        assert_eq!(order.tag.as_deref(), Some("mine"));

        let (order, tag) = tagged(OrderRequest::default());
        assert!(tag.starts_with("rs-"));
        assert_eq!(order.tag, Some(tag));
    }
}
