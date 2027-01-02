//! Single transactional authority for cross-host SDK workers and broker gateway.
use clap::Parser;
use rustyschwab::{
    SchwabClient, SchwabConfig,
    broker::TradingBackend,
    paper::{PaperBroker, PaperConfig},
    recovery::RecoveryWorker,
    risk::{PortfolioLimits, PortfolioRisk},
};
use std::{collections::HashMap, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
#[derive(Parser)]
#[command(about = "Shared Schwab authority; expose through an authenticated HTTPS reverse proxy")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:8766")]
    bind: SocketAddr,
    #[arg(long)]
    identity: PathBuf,
    #[arg(long)]
    policy: PathBuf,
    #[arg(long, required_unless_present = "paper", conflicts_with = "paper")]
    risk: Option<PathBuf>,
    /// Isolated paper configuration; never reads Schwab OAuth environment variables.
    #[arg(long, requires = "paper_state")]
    paper: Option<PathBuf>,
    #[arg(long, requires = "paper")]
    paper_state: Option<PathBuf>,
    /// Webhook told when a trader's intent first needs an operator's
    /// approval (https, or http to loopback).
    #[arg(long, env = rustyschwab_mcp::approvals::WEBHOOK_ENV)]
    approval_webhook: Option<String>,
}
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The authority installs no subscriber of its own, so a build with the
    // `otel` feature also starts logging to stderr (`RUST_LOG`, default
    // `info`); spans go to OTLP when the OTEL_* environment names an
    // endpoint. The guard flushes them when `main` returns.
    #[cfg(feature = "otel")]
    let _telemetry =
        rustyschwab::telemetry::init_otel("rustyschwab-authority", "info", std::io::stderr)?;
    let args = Args::parse();
    anyhow::ensure!(
        args.bind.ip().is_loopback(),
        "Authority binds loopback; terminate external HTTPS in a same-host/pod proxy"
    );
    let identity = rustyschwab_mcp::identity::JwtVerifier::new(serde_json::from_slice(
        &rustyschwab_mcp::read_config(&args.identity)?,
    )?)
    .await?;
    let notifier = args
        .approval_webhook
        .as_deref()
        .map(rustyschwab_mcp::approvals::Notifier::new)
        .transpose()?;
    let client: Arc<dyn TradingBackend>;
    let authority;
    let _recovery;
    if let Some(path) = args.paper {
        let paper_config: PaperConfig =
            serde_json::from_slice(&rustyschwab_mcp::read_config(path)?)?;
        let paper = Arc::new(
            PaperBroker::open(
                args.paper_state
                    .ok_or_else(|| anyhow::anyhow!("Paper state required"))?,
                paper_config,
            )
            .await?,
        );
        authority = Arc::new(
            rustyschwab_mcp::authority::Authority::new_paper(paper.clone(), identity, args.policy)
                .with_approval_notifier(notifier),
        );
        authority.validate()?;
        client = paper;
        _recovery = None;
    } else {
        let config = SchwabConfig::from_env()?;
        let (interval, baseline_max_age) =
            rustyschwab_mcp::status::freshness_from_env().map_err(anyhow::Error::msg)?;
        let live = SchwabClient::new(config)?;
        let limits: HashMap<String, PortfolioLimits> =
            serde_json::from_slice(&rustyschwab_mcp::read_config(
                args.risk
                    .ok_or_else(|| anyhow::anyhow!("Risk configuration required"))?,
            )?)?;
        anyhow::ensure!(
            !limits.is_empty(),
            "Required recovery accounts/risk limits must be configured"
        );
        rustyschwab_mcp::status::check_risk_freshness(interval, baseline_max_age, &limits)
            .map_err(anyhow::Error::msg)?;
        let accounts: Vec<String> = limits.keys().cloned().collect();
        let risk = Arc::new(PortfolioRisk::new(
            live.order_journal().database().clone(),
            limits,
        ));
        let live = Arc::new(live.with_risk_provider(risk.clone())?);
        authority = Arc::new(
            rustyschwab_mcp::authority::Authority::new(
                live.clone(),
                risk,
                identity,
                args.policy,
                accounts.clone(),
            )
            .with_approval_notifier(notifier),
        );
        authority.validate()?;
        live.init().await?;
        _recovery = Some(RecoveryWorker::start(live.clone(), accounts, 0, interval));
        client = live;
    }
    let listener = tokio::net::TcpListener::bind(args.bind).await?;
    let active_attempts = authority.active_attempts().clone();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serve = axum::serve(listener, rustyschwab_mcp::authority::router(authority))
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        });
    let serving = std::future::IntoFuture::into_future(serve);
    tokio::pin!(serving);
    tokio::select! {
        result = &mut serving => result?,
        _ = rustyschwab_mcp::shutdown_signal() => {
            client.begin_drain();
            let _ = stop.send(());
            let grace = Duration::from_secs(30);
            if let Ok(result) = tokio::time::timeout(grace, &mut serving).await {
                result?;
            }
            if tokio::time::timeout(grace, active_attempts.wait_drained())
                .await
                .is_err()
            {
                tracing::warn!(
                    in_flight = active_attempts.len(),
                    "timed out waiting for detached gateway dispatch tasks to finish"
                );
            }
        }
    }
    Ok(())
}
