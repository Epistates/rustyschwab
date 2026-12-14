//! Library surface for `rustyschwab-mcp` — consumed by the binary (`main.rs`)
//! and integration tests.

#![cfg_attr(docsrs, feature(doc_cfg))]

mod activity;
pub mod approvals;
pub mod authority;
mod authorized;
pub mod backend;
pub mod backtest;
pub mod contract;
pub mod dead_man;
pub mod delegation;
pub mod eval;
pub mod guardrails;
pub mod guidance;
pub mod identity;
pub mod journal;
pub mod metrics;
pub mod network;
mod order_status;
pub mod paper_replay;
mod performance;
pub mod policy;
pub mod portfolio;
mod preflight;
mod projection;
mod query;
mod redact;
pub mod server;
pub mod status;
pub mod stream_cache;
#[doc(hidden)]
pub mod testing;

pub use server::SchwabMcp;

/// The largest authorization file (policy, grants, identity, risk or paper
/// configuration) the server reads.
pub const CONFIG_FILE_LIMIT: u64 = 1024 * 1024;

/// Read an authorization file through [`rustyschwab::security::read_trusted_file`]:
/// it must be owned by this account (or root; SYSTEM or the Administrators
/// group on Windows) and changeable by no one else, since whoever can edit it
/// decides who may trade.
pub fn read_config(path: impl AsRef<std::path::Path>) -> anyhow::Result<Vec<u8>> {
    let path = path.as_ref();
    rustyschwab::security::read_trusted_file(path, CONFIG_FILE_LIMIT)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
}

/// Wait for Ctrl-C (or `SIGTERM` on Unix) to begin graceful process shutdown.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("Install SIGTERM handler");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
