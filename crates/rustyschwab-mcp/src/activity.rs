//! A principal's tool calls as they happen, for a person following the
//! agent live (`rustyschwab-dash`, or anything that tails the journal).
//!
//! Each call the principal makes, answered or refused, becomes one
//! `tool_call` entry in its journal's activity log
//! ([`OrderJournal::record_activity`]): the tool, its arguments (an order's
//! `rationale` included), how it ended, how long it took, and the venue
//! order id a write produced. Results are not kept: they can be large, and
//! the journal and the venue already hold what matters.
//!
//! The log is for watching, not evidence: writes are journaled and audited
//! on their own, and a note that cannot be written is logged and dropped
//! rather than holding up the call.

use std::time::Duration;

use crate::contract::ToolResult;
use rustyschwab::execution::OrderJournal;
use serde_json::{Value, json};
use turbomcp::McpResult;

/// The kind of activity entry a tool call writes.
pub const TOOL_CALL: &str = "tool_call";

/// Arguments longer than this, serialized, are noted as their size only.
const MAX_ARGUMENT_BYTES: usize = 4096;

/// Answers longer than this are not read for their source and order id.
const MAX_PARSED_BYTES: usize = 64 * 1024;

/// Characters of a refusal's message kept in the note.
const MAX_MESSAGE_CHARS: usize = 300;

/// Maximum queued activity notes before new notes are dropped rather than
/// growing memory without bound.
const QUEUE_CAPACITY: usize = 256;

struct Entry {
    journal: OrderJournal,
    principal: String,
    payload: Value,
}

/// Bounded background recorder for live activity entries.
#[derive(Clone)]
pub(crate) struct Recorder {
    tx: Option<tokio::sync::mpsc::Sender<Entry>>,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("enabled", &self.tx.is_some())
            .finish()
    }
}

impl Recorder {
    pub(crate) fn new() -> Self {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return Self { tx: None };
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Entry>(QUEUE_CAPACITY);
        handle.spawn(async move {
            while let Some(entry) = rx.recv().await {
                if let Err(e) = entry
                    .journal
                    .record_activity(&entry.principal, TOOL_CALL, entry.payload)
                    .await
                {
                    tracing::debug!(error = %e, "a tool call was not noted in the activity log");
                }
            }
        });
        Self { tx: Some(tx) }
    }

    pub(crate) fn note(
        &self,
        journal: &OrderJournal,
        principal: &str,
        tool: &str,
        arguments: Value,
        result: &McpResult<ToolResult>,
        took: Duration,
    ) {
        let Some(tx) = &self.tx else {
            return;
        };
        let payload = describe(tool, arguments, result, took);
        if tx
            .try_send(Entry {
                journal: journal.clone(),
                principal: principal.to_owned(),
                payload,
            })
            .is_err()
        {
            tracing::debug!("activity log queue full or closed; dropping tool_call note");
        }
    }
}

/// The `tool_call` payload: `tool`, `arguments`, `outcome` (`ok`, a failure
/// code, or `protocol_error`), `durationMs`, and when present `message`,
/// `source` and `orderId`.
pub fn describe(
    tool: &str,
    mut arguments: Value,
    result: &McpResult<ToolResult>,
    took: Duration,
) -> Value {
    crate::redact::apply(&mut arguments);
    let arguments = match serde_json::to_string(&arguments) {
        Ok(text) if text.len() <= MAX_ARGUMENT_BYTES => arguments,
        Ok(text) => json!({"omittedBytes": text.len()}),
        Err(_) => Value::Null,
    };
    let mut payload = json!({
        "tool": tool,
        "arguments": arguments,
        "durationMs": u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
    });
    let clip = |text: &str| {
        crate::redact::mask_accounts_in_text(
            &text.chars().take(MAX_MESSAGE_CHARS).collect::<String>(),
        )
    };
    match result {
        // An answer is the envelope as text; a large one (a chain, a
        // history) is not worth parsing for a note.
        Ok(result)
            if !result.is_error
                && crate::contract::first_text(result)
                    .is_some_and(|text| text.len() > MAX_PARSED_BYTES) =>
        {
            payload["outcome"] = "ok".into();
        }
        Ok(result) => {
            let reported = crate::contract::Reported::of(result);
            match &reported.failure {
                Some((code, message)) => {
                    payload["outcome"] = serde_json::to_value(code).unwrap_or(Value::Null);
                    payload["message"] = clip(message).into();
                }
                None if result.is_error => payload["outcome"] = "error".into(),
                None => payload["outcome"] = "ok".into(),
            }
            if let Some(source) = reported.body.as_ref().and_then(|b| b.get("source")) {
                payload["source"] = source.clone();
            }
            if let Some(order_id) = reported.order_id() {
                payload["orderId"] = order_id.into();
            }
        }
        Err(error) => {
            payload["outcome"] = "protocol_error".into();
            payload["message"] = clip(&error.to_string()).into();
        }
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::ToolFailureExt;

    /// A success as tools answer one: the envelope as JSON text.
    fn ok(content: Value) -> McpResult<ToolResult> {
        Ok(ToolResult::text(content.to_string()))
    }

    #[test]
    fn a_note_says_how_the_call_ended() {
        let placed = describe(
            "place_order",
            json!({"rationale": "breakout"}),
            &ok(json!({"source": "paper", "data": {"orderId": "41"}})),
            Duration::from_millis(12),
        );
        assert_eq!(placed["outcome"], "ok");
        assert_eq!(placed["orderId"], "41");
        assert_eq!(placed["source"], "paper");
        assert_eq!(placed["durationMs"], 12);
        assert_eq!(placed["arguments"]["rationale"], "breakout");

        let refused = describe(
            "place_order",
            json!({}),
            &Ok(crate::contract::ToolFailure::new(
                crate::contract::FailureCode::ApprovalRequired,
                "needs approval",
            )
            .into_result()),
            Duration::ZERO,
        );
        assert_eq!(refused["outcome"], "approval_required");
        assert_eq!(refused["message"], "needs approval");

        let big = describe(
            "get_quotes",
            json!({"symbols": "X".repeat(MAX_ARGUMENT_BYTES)}),
            &ok(json!({})),
            Duration::ZERO,
        );
        assert!(big["arguments"]["omittedBytes"].as_u64().unwrap() > MAX_ARGUMENT_BYTES as u64);
    }

    #[test]
    fn redacts_sensitive_arguments_and_protocol_errors() {
        let described = describe(
            "place_order",
            json!({
                "accountNumber": "123456789",
                "access_token": "secret",
                "description": "from 1234-5678"
            }),
            &Err(turbomcp::McpError::internal("failed for account 123456789")),
            Duration::from_millis(5),
        );
        assert!(described["arguments"].get("access_token").is_none());
        assert_eq!(described["arguments"]["accountNumber"], "***6789");
        assert_eq!(described["arguments"]["description"], "from ***5678");
        assert_eq!(described["outcome"], "protocol_error");
        let msg = described["message"].as_str().unwrap();
        assert!(!msg.contains("123456789"), "{msg}");
        assert!(msg.contains("***6789"), "{msg}");
    }
}
