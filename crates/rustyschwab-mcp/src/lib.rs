//! Library surface for `rustyschwab-mcp` — consumed by the binary (`main.rs`)
//! and integration tests.

#![cfg_attr(docsrs, feature(doc_cfg))]

mod activity;
pub mod approvals;
pub mod authority;
mod authorized;
pub mod backtest;
pub mod contract;
pub mod dead_man;
pub mod eval;
pub mod guidance;
pub mod identity;
pub mod journal;
pub mod metrics;
pub mod network;
pub mod paper_replay;
mod performance;
pub mod policy;
pub mod portfolio;
mod preflight;
pub mod server;
pub mod status;
pub mod stream_cache;
#[doc(hidden)]
pub mod testing;

pub use rustyschwab_control::{
    CONFIG_FILE_LIMIT, backend, delegation, guardrails, order_status, projection, query,
    read_config, redact,
};
pub use server::SchwabMcp;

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
