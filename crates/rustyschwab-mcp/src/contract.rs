//! The tool result contract every tool and the policy layer share.
//!
//! Transport-agnostic types (`Source`, `FailureCode`, `Disposition`,
//! `ToolFailure`, `refusal_keeps_approval`) live in `rustyschwab-control`;
//! this module adds the TurboMCP `CallToolResult` encoding, provenance
//! envelopes, redaction, response size limit, and `Reported` parser.

use std::future::Future;

use serde::Serialize;
use serde_json::{Value, json};
use turbomcp::prelude::*;

use crate::redact;

pub use rustyschwab_control::contract::{
    Disposition, FailureCode, MAX_RESPONSE_BYTES, Source, ToolFailure, refusal_keeps_approval,
};

/// A tool's answer: v4's neutral `CallToolResult`.
pub type ToolResult = neutral::CallToolResult;

/// Extension turning a transport-agnostic [`ToolFailure`] into an `isError`
/// [`ToolResult`].
pub trait ToolFailureExt {
    /// The `isError` tool result: text for the model, `structuredContent`
    /// for client middleware that must honour `retryable` without parsing.
    fn into_result(self) -> ToolResult;
}

impl ToolFailureExt for ToolFailure {
    fn into_result(self) -> ToolResult {
        let body = json!({ "error": self });
        let mut result = ToolResult::error(body.to_string());
        result.structured_content = Some(body);
        result
    }
}

/// The first text block of `result`, if any.
pub fn first_text(result: &ToolResult) -> Option<&str> {
    result.content.iter().find_map(|block| match block {
        neutral::Content::Text { text, .. } => Some(text.as_str()),
        _ => None,
    })
}

/// Wrap a Schwab or stream-cache response with its provenance, redacted.
pub fn envelope<T: Serialize>(source: Source, value: T) -> Result<Value, ToolFailure> {
    let mut data = serde_json::to_value(value)
        .map_err(|e| ToolFailure::internal("Response serialization failed", e))?;
    redact::apply(&mut data);
    Ok(json!({
        "asOf": rustyschwab_types::common::schwab_timestamp(jiff::Timestamp::now()),
        "source": source,
        "data": data,
    }))
}

/// A Schwab REST response with its provenance, redacted.
pub fn rest<T: Serialize>(value: T) -> Result<Value, ToolFailure> {
    envelope(Source::SchwabRest, value)
}

/// A locally computed payload, redacted, with no provenance envelope.
pub fn local(mut value: Value) -> Value {
    redact::apply(&mut value);
    value
}

/// Run one tool body: record `schwab_mcp_tool_calls_total{tool,outcome}`
/// and the duration histogram, encode the success compactly, and turn a
/// [`ToolFailure`] into its `isError` result. Never returns `Err`, so the
/// transport carries every outcome as a tool result.
///
/// The body is boxed here, once, so every tool's future is a pointer
/// wide. The `#[server]` macro dispatches all tools from one `async fn`
/// whose state and, in unoptimized builds, stack frame hold every tool's
/// future side by side; left inline, the bodies' client calls made that
/// frame close to a megabyte and the deeper tools overflowed a 2 MiB
/// thread.
pub(crate) fn run(
    tool: &'static str,
    body: impl Future<Output = Result<Value, ToolFailure>> + Send,
) -> impl Future<Output = McpResult<ToolResult>> + Send {
    let body = Box::pin(body);
    // Only the tool's name: arguments and results stay out of the span, so
    // nothing in a call leaves the process with it when `otel` export is on.
    let span = tracing::info_span!("mcp.tool", tool);
    tracing::Instrument::instrument(
        async move {
            let timer = crate::metrics::ToolTimer::start(tool);
            let failure = match body.await {
                Ok(value) => match encode(&value) {
                    Ok(text) => {
                        timer.success();
                        return Ok(ToolResult::text(text));
                    }
                    Err(failure) => failure,
                },
                Err(failure) => failure,
            };
            tracing::debug!(tool, code = ?failure.code, "tool call failed");
            Ok(failure.into_result())
        },
        span,
    )
}

/// Bring an argument-extraction failure into the contract.
///
/// The `#[tool]` macro answers a malformed `arguments` object with a bare
/// text `isError` result before the tool body runs. Every body in this
/// crate goes through `run`, which always attaches `structuredContent`
/// to a failure, so an error result without it can only be that case and
/// is re-issued as `invalid_arguments`.
pub fn normalize(result: ToolResult) -> ToolResult {
    if result.is_error && result.structured_content.is_none() {
        let message =
            first_text(&result).unwrap_or("Arguments did not match the tool's input schema");
        return ToolFailure::invalid_arguments(message).into_result();
    }
    result
}

/// What a tool result reports, read back through the contract: the failure
/// an `isError` result carries, or the parsed JSON text of a success. The
/// policy layer attributes a dispatch with it and the evaluation harness
/// scores with it, so neither parses result text on its own.
#[derive(Debug, Default)]
pub struct Reported {
    /// The failure and its message, when the result is an error with a
    /// contract code.
    pub failure: Option<(FailureCode, String)>,
    /// The success text as JSON; `None` for an error or non-JSON text.
    pub body: Option<Value>,
}

impl Reported {
    pub fn of(result: &ToolResult) -> Self {
        if result.is_error {
            let failure = result.structured_content.as_ref().and_then(|content| {
                let error = &content["error"];
                let code = serde_json::from_value(error["code"].clone()).ok()?;
                let message = error["message"].as_str().unwrap_or_default().to_owned();
                Some((code, message))
            });
            return Self {
                failure,
                body: None,
            };
        }
        Self {
            failure: None,
            body: first_text(result).and_then(|text| serde_json::from_str(text).ok()),
        }
    }

    /// The venue order id a submission (`data.orderId`) or a cancellation
    /// (`data.order_id`) reported.
    pub fn order_id(&self) -> Option<&str> {
        let data = &self.body.as_ref()?["data"];
        data["orderId"]
            .as_str()
            .or_else(|| data["order_id"].as_str())
    }
}

/// Compact JSON text, refused rather than clipped when it would exceed the
/// transport's message limit.
fn encode(value: &Value) -> Result<String, ToolFailure> {
    let text = value.to_string();
    let limit = MAX_RESPONSE_BYTES;
    if text.len() > limit {
        return Err(ToolFailure::new(
            FailureCode::ResponseTooLarge,
            format!(
                "Response is {} bytes, over the {limit} byte limit; narrow the request \
                 (fewer symbols or strikes, a shorter window, or a projection tool)",
                text.len()
            ),
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_result_is_structured_and_flagged() {
        let result = ToolFailure::not_permitted("Account not authorized")
            .with_intent("abc")
            .into_result();
        assert!(result.is_error);
        let structured = result.structured_content.clone().unwrap();
        assert_eq!(structured["error"]["code"], "not_permitted");
        assert_eq!(structured["error"]["disposition"], "not_permitted");
        assert_eq!(structured["error"]["retryable"], false);
        assert_eq!(structured["error"]["intentDigest"], "abc");
        assert!(structured["error"].get("attemptId").is_none());
        let text: Value = serde_json::from_str(first_text(&result).unwrap()).unwrap();
        assert_eq!(text, structured);
    }

    #[test]
    fn schwab_rejections_relay_their_reasons() {
        let rejected = rustyschwab::Error::Broker {
            status: reqwest::StatusCode::BAD_REQUEST,
            details: vec![rustyschwab::error::ApiError::new(
                Some("400".into()),
                "Bad Request",
                Some("Order price is not in a valid increment".into()),
            )],
            request_id: None,
        };
        let failure = ToolFailure::from(rejected);
        assert_eq!(failure.code, FailureCode::InvalidArguments);
        assert!(
            failure.message.contains("valid increment"),
            "{}",
            failure.message
        );
        let missing = ToolFailure::from(rustyschwab::Error::Broker {
            status: reqwest::StatusCode::NOT_FOUND,
            details: vec![],
            request_id: None,
        });
        assert_eq!(missing.code, FailureCode::NotFound);
        let outage = ToolFailure::from(rustyschwab::Error::Broker {
            status: reqwest::StatusCode::BAD_GATEWAY,
            details: vec![],
            request_id: None,
        });
        assert_eq!(outage.code, FailureCode::Unavailable);
        assert!(outage.retryable);
    }

    #[test]
    fn envelope_carries_provenance_and_redacts() {
        let value = envelope(
            Source::SchwabRest,
            json!({"accountNumber": "123456789", "streamerSocketUrl": "wss://x"}),
        )
        .unwrap();
        assert_eq!(value["source"], "schwab_rest");
        assert!(value["asOf"].as_str().unwrap().ends_with('Z'));
        assert_eq!(value["data"]["accountNumber"], "***6789");
        assert!(value["data"].get("streamerSocketUrl").is_none());
    }

    #[test]
    fn envelope_returns_internal_error_when_serialization_fails() {
        struct Unserializable;
        impl Serialize for Unserializable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("boom"))
            }
        }
        let failure = envelope(Source::SchwabRest, Unserializable).unwrap_err();
        assert_eq!(failure.code, FailureCode::Internal);
    }

    #[tokio::test]
    async fn oversized_successes_are_refused_not_clipped() {
        let huge = json!({"blob": "x".repeat(MAX_RESPONSE_BYTES)});
        let result = run("test", async { Ok(huge) }).await.unwrap();
        assert!(result.is_error);
        assert_eq!(
            result.structured_content.unwrap()["error"]["code"],
            "response_too_large"
        );
        let result = run("test", async { Ok(json!({"ok": true})) })
            .await
            .unwrap();
        assert!(!result.is_error);
        assert_eq!(first_text(&result), Some(r#"{"ok":true}"#));
    }
}
