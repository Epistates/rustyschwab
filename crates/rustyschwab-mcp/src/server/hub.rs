//! Streaming hub state, environment write switches, and stream teardown helpers.

use std::sync::Arc;

use rustyschwab::streaming::StreamClient;
use tokio::sync::RwLock as AsyncRwLock;

use crate::contract::ToolFailure;
use crate::stream_cache::StreamCache;

/// Env var that unlocks the write-side order tools
/// (`place_order`, `cancel_order`, `replace_order`).
///
/// Set to `1` / `true` to allow real trades. Unset or any other value keeps
/// them disabled — an LLM can still call `preview_order` to see the effect.
pub const ALLOW_TRADING_ENV: &str = "SCHWAB_MCP_ALLOW_TRADING";

/// Env var that unlocks `cancel_order` on its own; absent, it follows
/// [`ALLOW_TRADING_ENV`].
pub const ALLOW_CANCEL_ENV: &str = "SCHWAB_MCP_ALLOW_CANCEL";

/// The operator's write switches, read once at startup and fixed for the
/// server's life. Both are off unless the operator turns them on, so a
/// server built without consulting the environment cannot trade.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Switches {
    /// `place_order` and `replace_order`.
    pub trading: bool,
    /// `cancel_order`.
    pub cancel: bool,
}

impl Switches {
    /// The switches as the environment sets them.
    pub fn from_env() -> Self {
        let on = |value: Result<String, std::env::VarError>| {
            matches!(value.as_deref(), Ok("1" | "true" | "TRUE" | "yes" | "YES"))
        };
        let trading = on(std::env::var(ALLOW_TRADING_ENV));
        let cancel = std::env::var(ALLOW_CANCEL_ENV)
            .map(|v| on(Ok(v)))
            .unwrap_or(trading);
        Self { trading, cancel }
    }

    /// Whether `op`, one of the write tools, is unlocked.
    pub fn allows(self, op: &str) -> bool {
        if op == "cancel_order" {
            self.cancel
        } else {
            self.trading
        }
    }

    pub(crate) fn require(self, op: &str) -> Result<(), ToolFailure> {
        if self.allows(op) {
            Ok(())
        } else {
            let env_hint = if op == "cancel_order" {
                format!("{ALLOW_CANCEL_ENV}=1 (or {ALLOW_TRADING_ENV}=1)")
            } else {
                format!("{ALLOW_TRADING_ENV}=1")
            };
            Err(ToolFailure::not_permitted(format!(
                "{op} is disabled on this server. The operator must set {env_hint} to \
                 enable this operation."
            )))
        }
    }
}

/// Env var naming the account hashes whose baselines the recovery worker
/// maintains and readiness requires (comma-separated).
pub const RECOVERY_ACCOUNTS_ENV: &str = "SCHWAB_RECOVERY_ACCOUNTS";

/// How often the recovery worker reconciles each trading account, in
/// milliseconds (1000–60000, default 2000). Each pass costs about two
/// requests per account; see [`rustyschwab::recovery::RecoveryWorker::start`].
pub const RECOVERY_INTERVAL_ENV: &str = "SCHWAB_RECOVERY_INTERVAL_MS";

/// Parse [`RECOVERY_INTERVAL_ENV`]; unset is two seconds.
pub fn parse_recovery_interval(raw: Option<&str>) -> Result<std::time::Duration, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(std::time::Duration::from_secs(2)),
        Some(raw) => raw
            .parse::<u64>()
            .ok()
            .filter(|ms| (1_000..=60_000).contains(ms))
            .map(std::time::Duration::from_millis)
            .ok_or_else(|| format!("{RECOVERY_INTERVAL_ENV} must be 1000-60000 ms, got {raw:?}")),
    }
}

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

/// The process's streaming state: the Schwab login's one stream, its
/// snapshot cache and the task feeding it.
///
/// Every server built over the same backend shares one hub, so a policy
/// reload that rebuilds the per-principal servers keeps the live stream
/// (and its lease on the login's streamer slot) rather than orphaning it,
/// and every principal's status reports the same stream.
#[derive(Clone, Default)]
pub struct StreamHub {
    pub(super) stream: Arc<AsyncRwLock<Option<StreamClient>>>,
    /// Held for the whole of a connect or disconnect, so the slow steps of
    /// one (the handshake runs up to tens of seconds) do not hold `stream`,
    /// which every status and snapshot read needs.
    pub(super) connecting: Arc<tokio::sync::Mutex<()>>,
    pub(super) cache: StreamCache,
    pub(super) feeder: Arc<AsyncRwLock<Option<tokio::task::JoinHandle<()>>>>,
}
impl std::fmt::Debug for StreamHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamHub").finish_non_exhaustive()
    }
}
pub(super) async fn teardown_stream_slots(
    stream: &AsyncRwLock<Option<StreamClient>>,
    feeder: &AsyncRwLock<Option<tokio::task::JoinHandle<()>>>,
    cache: &StreamCache,
) -> bool {
    let taken = stream.write().await.take();
    let existed = taken.is_some();
    if let Some(client) = taken {
        client.disconnect().await;
    }
    if let Some(handle) = feeder.write().await.take() {
        handle.abort();
    }
    cache.clear_all();
    metrics::gauge!(crate::metrics::STREAM_RECOVERY_READY).set(0.0);
    existed
}

impl StreamHub {
    pub fn new() -> Self {
        Self::default()
    }
    /// Disconnect the stream and stop its feeder. Idempotent.
    pub async fn shutdown(&self) {
        let _connecting = self.connecting.lock().await;
        teardown_stream_slots(&self.stream, &self.feeder, &self.cache).await;
    }
    #[cfg(test)]
    pub(crate) fn cache(&self) -> &StreamCache {
        &self.cache
    }
}

pub(super) fn not_connected() -> ToolFailure {
    ToolFailure::invalid_arguments("Stream is not connected; call stream_connect first")
}
