//! `rustyschwab-mcp` — MCP server exposing the rustyschwab SDK as MCP tools.
//!
//! Live mode reads OAuth credentials + token store path from environment
//! variables (see README), refreshes tokens on the fly via `AuthManager`,
//! and offers every `SchwabClient` method as an MCP tool. Paper mode
//! (`SCHWAB_MCP_PAPER_CONFIG` + `SCHWAB_MCP_PAPER_STATE`) serves the same
//! tools over the isolated paper venue and needs no Schwab credentials.
//!
//! Transport is selected at runtime via `SCHWAB_MCP_TRANSPORT`:
//! - unset / `stdio` (default) — for Claude Desktop + local MCP clients
//! - `http` — bind `SCHWAB_MCP_BIND` (default `127.0.0.1:8765`)
//! - `websocket` — bind `SCHWAB_MCP_BIND` (default `127.0.0.1:8765`)

use anyhow::Context;
use metrics_exporter_prometheus::PrometheusBuilder;
use rustyschwab::paper::{PaperBroker, PaperConfig};
use rustyschwab::{SchwabClient, SchwabConfig};
use rustyschwab_mcp::SchwabMcp;
use rustyschwab_mcp::backend::{Backend, Paper};
use rustyschwab_mcp::server::{RECOVERY_ACCOUNTS_ENV, Switches, recovery_accounts};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(not(feature = "otel"))]
use tracing_subscriber::EnvFilter;
use turbomcp::prelude::stdio;

/// Env var that opts a network transport into binding beyond loopback.
const ALLOW_REMOTE_ENV: &str = "SCHWAB_MCP_ALLOW_REMOTE";

/// Separate env var that opts the Prometheus metrics endpoint into binding beyond loopback.
const METRICS_ALLOW_REMOTE_ENV: &str = "SCHWAB_METRICS_ALLOW_REMOTE";

/// Env vars that select paper mode: the venue's configuration and its
/// durable state file, the same pair `rustyschwab-paper` and `rustyschwab-authority
/// --paper` take.
const PAPER_CONFIG_ENV: &str = "SCHWAB_MCP_PAPER_CONFIG";
const PAPER_STATE_ENV: &str = "SCHWAB_MCP_PAPER_STATE";

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).as_deref(),
        Ok("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

fn remote_bind_allowed() -> bool {
    env_flag(ALLOW_REMOTE_ENV)
}

fn metrics_remote_bind_allowed() -> bool {
    env_flag(METRICS_ALLOW_REMOTE_ENV)
}

/// Remote binds require an explicit deployment opt-in and TLS termination.
/// Every network request is authenticated by `network::Credentials`.
fn guard_network_bind(transport: &str, addr: SocketAddr, allow_remote: bool) -> anyhow::Result<()> {
    guard_bind_with_env(transport, addr, allow_remote, ALLOW_REMOTE_ENV)
}

fn guard_bind_with_env(
    transport: &str,
    addr: SocketAddr,
    allow_remote: bool,
    env_var: &str,
) -> anyhow::Result<()> {
    if !addr.ip().is_loopback() && !allow_remote {
        anyhow::bail!(
            "Remote {transport} bind {addr} requires {env_var}=1 \
             and a TLS-terminating proxy"
        );
    }
    Ok(())
}

/// The Prometheus scrape address, when the user opts in via
/// `SCHWAB_METRICS_BIND=host:port`. Kept opt-in so stdio-transport
/// deployments (Claude Desktop etc.) don't accidentally expose a network
/// port.
fn metrics_bind() -> anyhow::Result<Option<SocketAddr>> {
    std::env::var("SCHWAB_METRICS_BIND")
        .ok()
        .map(|bind| {
            let addr: SocketAddr = bind.parse().with_context(|| {
                format!("SCHWAB_METRICS_BIND={bind:?} is not a valid host:port")
            })?;
            guard_bind_with_env(
                "metrics",
                addr,
                metrics_remote_bind_allowed(),
                METRICS_ALLOW_REMOTE_ENV,
            )?;
            Ok(addr)
        })
        .transpose()
}

/// Install the Prometheus recorder + scrape listener when
/// `SCHWAB_METRICS_BIND` is set.
fn install_prometheus() -> anyhow::Result<()> {
    if let Some(addr) = metrics_bind()? {
        PrometheusBuilder::new()
            .with_http_listener(addr)
            .install()
            .context("failed to install Prometheus metrics recorder / listener")?;
        rustyschwab_mcp::metrics::describe();
        tracing::info!(%addr, "metrics: Prometheus scrape endpoint live at http://<bind>/metrics");
    } else {
        tracing::debug!(
            "metrics: disabled (set SCHWAB_METRICS_BIND=127.0.0.1:9090 \
             to expose Prometheus scrape endpoint)"
        );
    }
    Ok(())
}

/// Bucket bounds for the duration histograms, in seconds. OpenTelemetry's
/// defaults start at 0 and step by 5 to 10000, which flattens every
/// latency this server records into the first bucket.
#[cfg(feature = "otel")]
const SECONDS_BUCKETS: [f64; 13] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];

/// Install one global `metrics` recorder that feeds the OTLP exporter and,
/// when `SCHWAB_METRICS_BIND` is set, the Prometheus listener too: the
/// facade takes a single recorder, so the two share it through a fan-out.
#[cfg(feature = "otel")]
fn install_metrics_with_otel(
    mut otel: rustyschwab::telemetry::OpenTelemetryRecorder,
) -> anyhow::Result<()> {
    use metrics_util::layers::FanoutBuilder;

    let histograms = rustyschwab::metrics::CATALOG
        .iter()
        .chain(rustyschwab_mcp::metrics::CATALOG)
        .filter(|metric| metric.kind == rustyschwab::metrics::MetricKind::Histogram)
        .map(|metric| metric.name);
    otel.set_histogram_bounds_mut(histograms, &SECONDS_BUCKETS);

    let mut fanout = FanoutBuilder::default().add_recorder(otel);
    if let Some(addr) = metrics_bind()? {
        let (recorder, exporter) = PrometheusBuilder::new()
            .with_http_listener(addr)
            .build()
            .context("failed to build the Prometheus metrics recorder / listener")?;
        tokio::spawn(async move {
            if let Err(error) = exporter.await {
                tracing::error!(?error, "metrics: the Prometheus listener stopped");
            }
        });
        fanout = fanout.add_recorder(recorder);
        tracing::info!(%addr, "metrics: Prometheus scrape endpoint live at http://<bind>/metrics");
    }
    metrics::set_global_recorder(fanout.build())
        .map_err(|_| anyhow::anyhow!("a metrics recorder is already installed"))?;
    rustyschwab_mcp::metrics::describe();
    tracing::info!("metrics: exporting over OTLP");
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Optional `.env` — ignored if not present
    dotenvy::dotenv().ok();

    // MCP uses stdout for protocol traffic — tracing must go to stderr.
    // With the `otel` feature the subscriber also exports spans over OTLP
    // when the OTEL_* environment names an endpoint; the guard flushes them
    // when `main` returns.
    #[cfg(feature = "otel")]
    let mut telemetry =
        rustyschwab::telemetry::init_otel("rustyschwab-mcp", "info", std::io::stderr)
            .context("failed to set up OpenTelemetry export")?;
    #[cfg(not(feature = "otel"))]
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    #[cfg(feature = "otel")]
    match telemetry
        .metrics_recorder()
        .context("failed to set up OpenTelemetry metrics export")?
    {
        Some(otel) => install_metrics_with_otel(otel)?,
        None => install_prometheus()?,
    }
    #[cfg(not(feature = "otel"))]
    install_prometheus()?;

    let switches = Switches::from_env();
    let (backend, _recovery) = match (
        std::env::var_os(PAPER_CONFIG_ENV),
        std::env::var_os(PAPER_STATE_ENV),
    ) {
        (Some(config), _) => (paper_backend(PathBuf::from(config)).await?, None),
        (None, Some(_)) => anyhow::bail!("{PAPER_STATE_ENV} requires {PAPER_CONFIG_ENV}"),
        (None, None) => live_backend(switches).await?,
    };
    tracing::info!(mode = backend.mode(), "MCP execution backend ready");
    let _metrics_refresh = if std::env::var_os("SCHWAB_METRICS_BIND").is_some() {
        let refresh_backend = backend.clone();
        Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
            loop {
                ticker.tick().await;
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    refresh_backend.readiness(rustyschwab_mcp::status::baseline_max_age_ms()),
                )
                .await;
            }
        }))
    } else {
        None
    };
    let _health = if let Ok(bind) = std::env::var("SCHWAB_HEALTH_BIND") {
        let addr: SocketAddr = bind.parse()?;
        anyhow::ensure!(
            addr.ip().is_loopback(),
            "Health listener must bind to loopback; expose it through your operations gateway"
        );
        let readiness_backend = backend.clone();
        let probe_capacity = Arc::new(tokio::sync::Semaphore::new(4));
        let health = axum::Router::new()
            .route("/livez", axum::routing::get(|| async { "ok" }))
            .route(
                "/readyz",
                axum::routing::get(move || {
                    let backend = readiness_backend.clone();
                    async move {
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            backend.readiness(rustyschwab_mcp::status::baseline_max_age_ms()),
                        )
                        .await
                        {
                            Ok(Ok(report)) => {
                                let ready = if switches.trading {
                                    report.trading_ready
                                } else {
                                    report.reads_ready
                                };
                                let mut body = serde_json::to_value(report).unwrap_or_default();
                                body["mode"] = backend.mode().into();
                                (
                                    if ready {
                                        axum::http::StatusCode::OK
                                    } else {
                                        axum::http::StatusCode::SERVICE_UNAVAILABLE
                                    },
                                    axum::Json(body),
                                )
                            }
                            _ => (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                axum::Json(serde_json::json!({
                                    "readsReady": false,
                                    "tradingReady": false,
                                    "storageHealthy": false,
                                    "mode": backend.mode(),
                                })),
                            ),
                        }
                    }
                }),
            )
            .layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let cap = probe_capacity.clone();
                    async move {
                        if !rustyschwab_mcp::network::is_loopback_request(req.headers()) {
                            return axum::response::IntoResponse::into_response((
                                axum::http::StatusCode::FORBIDDEN,
                                "forbidden",
                            ));
                        }
                        let Ok(_permit) = cap.try_acquire_owned() else {
                            return axum::response::IntoResponse::into_response((
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                "busy",
                            ));
                        };
                        next.run(req).await
                    }
                },
            ));
        let listener = tokio::net::TcpListener::bind(addr).await?;
        Some(tokio::spawn(async move {
            let _ = axum::serve(listener, health).await;
        }))
    } else {
        None
    };
    let transport = std::env::var("SCHWAB_MCP_TRANSPORT").unwrap_or_else(|_| "stdio".into());
    let call_timeout = rustyschwab_mcp::policy::call_timeout()?;
    let policies: Vec<rustyschwab_mcp::policy::PrincipalPolicy> =
        match std::env::var("SCHWAB_MCP_POLICY_FILE") {
            Ok(path) => serde_json::from_slice(&rustyschwab_mcp::read_config(path)?)?,
            Err(_) if transport == "stdio" && switches == Switches::default() => {
                // What the macro's `run_stdio` does, with the call limit:
                // this server only reads, so turbomcp's own limit (a
                // JSON-RPC timeout error) is all a call past it needs.
                SchwabMcp::new(backend, switches)
                    .into_server()
                    .with_call_timeout(call_timeout)
                    .serve(stdio())
                    .await?;
                return Ok(());
            }
            Err(_) => anyhow::bail!("Network access and trading require SCHWAB_MCP_POLICY_FILE"),
        };
    let identity_file = std::env::var_os("SCHWAB_MCP_IDENTITY_FILE");
    rustyschwab_mcp::policy::validate_policies(
        &policies,
        transport != "stdio" && identity_file.is_none(),
    )?;
    let hub = rustyschwab_mcp::server::StreamHub::new();
    let notifier = rustyschwab_mcp::approvals::Notifier::from_env()
        .with_context(|| format!("Invalid {}", rustyschwab_mcp::approvals::WEBHOOK_ENV))?;
    let liveness = rustyschwab_mcp::dead_man::Liveness::default();
    let active_attempts = rustyschwab_mcp::journal::ActiveAttempts::new();
    let servers: Vec<_> = policies
        .into_iter()
        .map(|policy| {
            rustyschwab_mcp::policy::AuthorizedServer::with_stream_hub(
                backend.clone(),
                switches,
                policy,
                hub.clone(),
            )
            .with_approval_notifier(notifier.clone())
            .with_liveness(liveness.clone())
            .with_active_attempts(active_attempts.clone())
            .with_call_timeout(call_timeout)
        })
        .collect();
    if transport == "stdio" {
        let principal = std::env::var("SCHWAB_MCP_PRINCIPAL")
            .context("Set SCHWAB_MCP_PRINCIPAL for policy-controlled stdio")?;
        let server = servers
            .into_iter()
            .find(|s| s.principal.name == principal)
            .context("Unknown stdio principal")?;
        // A stdio client that disconnects or crashes takes its session with
        // it, but not its orders: the process stays until the principal's
        // dead-man switch has had its say.
        let watching = server.clone();
        server.run_stdio().await?;
        backend.trading().begin_drain();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            active_attempts.wait_drained(),
        )
        .await;
        tokio::select! {
            () = watching.outlive_client() => {}
            () = rustyschwab_mcp::shutdown_signal() => {}
        }
    } else {
        anyhow::ensure!(
            matches!(transport.as_str(), "http" | "websocket" | "ws"),
            "Unsupported MCP transport"
        );
        let bind = std::env::var("SCHWAB_MCP_BIND").unwrap_or_else(|_| "127.0.0.1:8765".into());
        let addr: SocketAddr = bind.parse()?;
        guard_network_bind(&transport, addr, remote_bind_allowed())?;
        let identity = match identity_file {
            Some(path) => Some(
                rustyschwab_mcp::identity::JwtVerifier::new(serde_json::from_slice(
                    &rustyschwab_mcp::read_config(path)?,
                )?)
                .await?,
            ),
            None => None,
        };
        let network = rustyschwab_mcp::network::network_reloadable(
            servers,
            identity,
            std::env::var_os("SCHWAB_MCP_POLICY_FILE").map(std::path::PathBuf::from),
        )
        .with_allowed_hosts(rustyschwab_mcp::network::allowed_hosts_from_env());
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let stop = turbomcp::CancellationToken::new();
        let serving: std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>>>> =
            if transport == "http" {
                let app = network.http_router();
                let stopped = stop.clone();
                Box::pin(async move {
                    axum::serve(
                        listener,
                        app.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .with_graceful_shutdown(async move { stopped.cancelled().await })
                    .await
                    .map_err(anyhow::Error::from)
                })
            } else {
                let stopped = stop.clone();
                Box::pin(async move { network.serve_websocket(listener, stopped).await })
            };
        tokio::pin!(serving);
        tokio::select! {
            result = &mut serving => result?,
            _ = rustyschwab_mcp::shutdown_signal() => {
                backend.trading().begin_drain();
                stop.cancel();
                // Long-lived transports must not prevent bounded process exit.
                let grace = std::time::Duration::from_secs(30);
                if let Ok(result) = tokio::time::timeout(grace, &mut serving).await {
                    result?;
                }
                if tokio::time::timeout(grace, active_attempts.wait_drained())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        in_flight = active_attempts.len(),
                        "timed out waiting for detached write tasks to finish"
                    );
                }
            }
        }
    }

    Ok(())
}

/// The live Schwab backend: credentials, risk policy when trading is on,
/// and the recovery worker that keeps the trading accounts' baselines.
async fn live_backend(
    switches: Switches,
) -> anyhow::Result<(Backend, Option<rustyschwab::recovery::RecoveryWorker>)> {
    let config = SchwabConfig::from_env().context(
        "failed to load SchwabConfig from environment \
         (set SCHWAB_APP_KEY, SCHWAB_APP_SECRET, etc.; or SCHWAB_MCP_PAPER_CONFIG for paper mode)",
    )?;
    let requests_per_second = config
        .client
        .rate_limit
        .enabled
        .then_some(config.client.rate_limit.requests_per_second);
    let (recovery_interval, baseline_max_age) =
        rustyschwab_mcp::status::freshness_from_env().map_err(anyhow::Error::msg)?;

    let mut client = SchwabClient::new(config).context("failed to construct SchwabClient")?;
    match std::env::var("SCHWAB_RISK_POLICY_FILE") {
        Ok(path) => {
            let accounts = serde_json::from_slice(&rustyschwab_mcp::read_config(path)?)?;
            rustyschwab_mcp::status::check_risk_freshness(
                recovery_interval,
                baseline_max_age,
                &accounts,
            )
            .map_err(anyhow::Error::msg)?;
            let risk = rustyschwab::risk::PortfolioRisk::new(
                client.order_journal().database().clone(),
                accounts,
            );
            client = client.with_risk_provider(Arc::new(risk))?;
        }
        Err(_) if switches.trading => anyhow::bail!(
            "MCP trading requires SCHWAB_RISK_POLICY_FILE and a reconciled portfolio baseline"
        ),
        Err(_) => {}
    }
    client
        .init()
        .await
        .context("SchwabClient::init failed — are OAuth tokens present at SCHWAB_TOKENS_FILE?")?;
    tracing::info!("Schwab client ready — tokens loaded");

    let client = Arc::new(client);
    let recovery_accounts = recovery_accounts();
    anyhow::ensure!(
        !switches.trading || !recovery_accounts.is_empty(),
        "MCP trading requires {RECOVERY_ACCOUNTS_ENV}"
    );
    let recovery = if recovery_accounts.is_empty() {
        None
    } else {
        if let Some(rps) = requests_per_second {
            let share = rustyschwab::recovery::budget_share(
                recovery_accounts.len(),
                recovery_interval,
                rps,
            );
            if share > 0.5 {
                tracing::warn!(
                    accounts = recovery_accounts.len(),
                    interval_ms = recovery_interval.as_millis() as u64,
                    share = format!("{:.0}%", share * 100.0),
                    "Reconciliation alone uses over half the request budget; raise \
                     SCHWAB_RECOVERY_INTERVAL_MS (and the risk policy's \
                     max_snapshot_age_ms with SCHWAB_BASELINE_MAX_AGE_MS) or reconcile fewer accounts"
                );
            }
        }
        Some(rustyschwab::recovery::RecoveryWorker::start(
            client.clone(),
            recovery_accounts,
            0,
            recovery_interval,
        ))
    };
    Ok((Backend::Live(client), recovery))
}

/// The paper venue from its configuration and state files. No Schwab
/// credential is read unless `SCHWAB_APP_KEY` is set, in which case a
/// client is built for market data only; the venue never routes an order
/// to it.
async fn paper_backend(config: PathBuf) -> anyhow::Result<Backend> {
    let state = std::env::var_os(PAPER_STATE_ENV)
        .map(PathBuf::from)
        .with_context(|| format!("{PAPER_CONFIG_ENV} requires {PAPER_STATE_ENV}"))?;
    let config: PaperConfig = serde_json::from_slice(&rustyschwab_mcp::read_config(&config)?)
        .context("invalid paper configuration")?;
    let broker = Arc::new(
        PaperBroker::open(state, config)
            .await
            .context("failed to open the paper broker")?,
    );
    let market_data = if std::env::var_os("SCHWAB_APP_KEY").is_some() {
        let config =
            SchwabConfig::from_env().context("failed to load SchwabConfig for market data")?;
        let client = SchwabClient::new(config).context("failed to construct SchwabClient")?;
        client.init().await.context(
            "SchwabClient::init failed — are OAuth tokens present at SCHWAB_TOKENS_FILE?",
        )?;
        tracing::info!("Schwab market data ready for the paper venue — tokens loaded");
        Some(Arc::new(client))
    } else {
        tracing::info!("Paper venue without Schwab market data: quotes are the venue's own");
        None
    };
    Ok(Backend::Paper(Paper {
        broker,
        market_data,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn loopback_binds_pass_regardless_of_opt_in() {
        assert!(guard_network_bind("HTTP", addr("127.0.0.1:8765"), false).is_ok());
        assert!(guard_network_bind("HTTP", addr("[::1]:8765"), false).is_ok());
    }

    #[test]
    fn non_loopback_refused_without_opt_in() {
        assert!(guard_network_bind("HTTP", addr("0.0.0.0:8765"), false).is_err());
        assert!(guard_network_bind("WebSocket", addr("192.168.1.10:8765"), false).is_err());
    }

    #[test]
    fn non_loopback_allowed_with_opt_in() {
        assert!(guard_network_bind("HTTP", addr("0.0.0.0:8765"), true).is_ok());
    }

    #[test]
    fn metrics_remote_bind_names_separate_env_var() {
        let err = guard_bind_with_env(
            "metrics",
            addr("0.0.0.0:9090"),
            false,
            METRICS_ALLOW_REMOTE_ENV,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("SCHWAB_METRICS_ALLOW_REMOTE"), "{err}");
        assert!(!err.contains("SCHWAB_MCP_ALLOW_REMOTE"), "{err}");
    }
}
