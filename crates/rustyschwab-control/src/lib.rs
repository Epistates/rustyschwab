//! Shared control plane for `rustyschwab-mcp`, `rustyschwab-console`, and
//! operator interfaces: policy, delegation, guardrails, approvals, redaction,
//! dispatch evidence, transport-agnostic failure contract, text sanitization,
//! host/loopback checks, query/projection/order-status helpers, and the
//! live/paper [`backend::Backend`].

#![cfg_attr(docsrs, feature(doc_cfg))]

use std::path::{Path, PathBuf};

use rustyschwab::execution::OrderJournal;

pub mod approvals;
pub mod backend;
pub mod contract;
pub mod delegation;
pub mod dispatch;
pub mod guardrails;
pub mod net;
pub mod order_status;
pub mod policy;
pub mod projection;
pub mod query;
pub mod redact;
pub mod text;

/// The largest authorization file (policy, grants, identity, risk or paper
/// configuration) read by the server or console.
pub const CONFIG_FILE_LIMIT: u64 = 1024 * 1024;

/// Read an authorization file through [`rustyschwab::security::read_trusted_file`]:
/// it must be owned by this account (or root; SYSTEM or the Administrators
/// group on Windows) and changeable by no one else, since whoever can edit it
/// decides who may trade.
pub fn read_config(path: impl AsRef<Path>) -> anyhow::Result<Vec<u8>> {
    let path = path.as_ref();
    rustyschwab::security::read_trusted_file(path, CONFIG_FILE_LIMIT)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
}

/// How far back to ask for orders: one day inside Schwab's 60-day list
/// horizon, so a window built from a slightly skewed clock still lands
/// within it. Reconciliation chunks its scan the same way. An order
/// entered before the horizon is reachable by `get_order` only.
pub const ORDER_LOOKBACK_DAYS: i64 = 59;

/// Env var naming the account hashes whose baselines the recovery worker
/// maintains and readiness requires (comma-separated).
pub const RECOVERY_ACCOUNTS_ENV: &str = "SCHWAB_RECOVERY_ACCOUNTS";

/// The accounts readiness is judged against; empty when trading is off and
/// no recovery worker runs.
pub fn recovery_accounts() -> Vec<String> {
    std::env::var(RECOVERY_ACCOUNTS_ENV)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The shortest window `dead_man_secs` may set. Shorter than an agent takes
/// to think between calls, the switch would cancel orders of a principal
/// that is working normally.
pub const MIN_DEAD_MAN_WINDOW_SECS: u32 = 30;

/// The longest window `dead_man_secs` may set: a day, the life of a DAY
/// order. A longer silence is not one the switch is for.
pub const MAX_DEAD_MAN_WINDOW_SECS: u32 = 86_400;

/// The principal's heartbeat: a file beside its audit journal (which is the
/// principal's own) whose modification time is its last call through any
/// process sharing that state. A watcher whose window has run out checks
/// it, so one principal served by two processes (or a client that came back
/// through a new one) is not cancelled by the process it stopped using.
pub fn heartbeat_path(audit: &OrderJournal) -> PathBuf {
    let mut path = audit.path().as_os_str().to_owned();
    path.push(".alive");
    path.into()
}
