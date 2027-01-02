//! Write-dispatch evidence encoding and rationale validation shared across
//! policy evaluation, guardrails, journaling, and operator views.

use crate::contract::{FailureCode, ToolFailure};

/// The longest `rationale` a write tool accepts, in characters.
pub const MAX_RATIONALE_CHARS: usize = 2000;

/// Validate a write tool's `rationale`: absent, or non-blank text of at
/// most [`MAX_RATIONALE_CHARS`] characters. Judged by the policy review
/// before any approval is consumed, and by the tool itself.
pub fn check_rationale(rationale: Option<&str>) -> Result<(), ToolFailure> {
    let Some(text) = rationale else {
        return Ok(());
    };
    if text.trim().is_empty() {
        return Err(ToolFailure::invalid_arguments(
            "rationale must say why, or be omitted",
        ));
    }
    let chars = text.chars().count();
    if chars > MAX_RATIONALE_CHARS {
        return Err(ToolFailure::invalid_arguments(format!(
            "rationale is {chars} characters; at most {MAX_RATIONALE_CHARS} are journaled"
        )));
    }
    Ok(())
}

const COMPLETED: &str = "MCP dispatch completed";
const FAILED: &str = "MCP dispatch returned error";
const RECONCILE: &str = "consult SDK submission journal";

/// How a write dispatch ended, as the audit outcome's evidence records
/// it and the journal reads it back. The SDK journal owns broker
/// reconciliation; this attributes the dispatch without claiming a tool
/// success is a fill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatch {
    /// The tool answered a success; `order_id` is the venue's id for the
    /// order placed, replaced or canceled, when the answer carried one.
    Completed { order_id: Option<String> },
    /// The tool answered a contract failure with `code`, or a protocol
    /// error (no code).
    Failed { code: Option<FailureCode> },
}

impl Dispatch {
    /// The audit outcome's evidence.
    pub fn evidence(&self) -> String {
        match self {
            Self::Completed { order_id: Some(id) } => format!("{COMPLETED}; venue order {id}"),
            Self::Completed { order_id: None } => format!("{COMPLETED}; {RECONCILE}"),
            Self::Failed { code: Some(code) } => format!("{FAILED} ({code}); {RECONCILE}"),
            Self::Failed { code: None } => format!("{FAILED}; {RECONCILE}"),
        }
    }

    /// The dispatch an evidence string records; `None` for evidence this
    /// server did not write.
    pub fn parse(evidence: &str) -> Option<Self> {
        if let Some(rest) = evidence.strip_prefix(COMPLETED) {
            let order_id = rest
                .strip_prefix("; venue order ")
                .map(|id| id.split(';').next().unwrap_or(id).trim())
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            Some(Self::Completed { order_id })
        } else if let Some(rest) = evidence.strip_prefix(FAILED) {
            let code = rest
                .strip_prefix(" (")
                .and_then(|rest| rest.split(')').next())
                .and_then(|name| name.parse().ok());
            Some(Self::Failed { code })
        } else {
            None
        }
    }
}
