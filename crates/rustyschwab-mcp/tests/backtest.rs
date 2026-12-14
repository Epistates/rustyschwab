//! `run_backtest` and `stream_wait` behavior tests.
mod common;

use common::call;
use rustyschwab_mcp::backend::Backend;
use rustyschwab_mcp::server::{SchwabMcp, Switches};
use serde_json::{Value, json};
use std::sync::Arc;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

fn mk_bar(datetime: i64, open: f64, high: f64, low: f64, close: f64, volume: i64) -> Value {
    json!({
        "datetime": datetime,
        "open": open,
        "high": high,
        "low": low,
        "close": close,
        "volume": volume,
    })
}

fn plain_server() -> (SchwabMcp, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let client = rustyschwab::SchwabClient::new(
        rustyschwab::config::ConfigBuilder::new()
            .oauth(rustyschwab::OAuthConfig {
                app_key: "x".repeat(32),
                app_secret: "y".repeat(16),
                tokens_file: dir.path().join("tokens.json"),
                ..rustyschwab::OAuthConfig::default()
            })
            .streaming(None)
            .build()
            .unwrap(),
    )
    .unwrap();
    (
        SchwabMcp::new(Backend::Live(Arc::new(client)), Switches::default()),
        dir,
    )
}

#[tokio::test]
async fn inline_backtest_runs_crossover_and_signals_with_zero_live_writes() {
    let (server, _dir) = plain_server();
    // 2026-01-05 10:00 EST = 1767625200000 ms (inside NY regular session)
    let base = 1_767_625_200_000_i64;
    let prices = [
        100.0, 99.0, 98.0, 100.0, 103.0, 107.0, 112.0, 118.0, 114.0, 108.0, 102.0, 98.0,
    ];
    let candles: Vec<Value> = prices
        .iter()
        .enumerate()
        .map(|(i, &p)| mk_bar(base + (i as i64) * 60_000, p, p + 0.5, p - 0.5, p, 10_000))
        .collect();

    let result = call(
        &server,
        "run_backtest",
        json!({
            "symbols": ["AAPL"],
            "candles": {"AAPL": candles},
            "starting_cash": "10000",
            "strategy": {
                "kind": "sma_crossover",
                "fast_period": 2,
                "slow_period": 4,
                "position_size": "10"
            },
            "simulation": {
                "spread_bps": "2",
                "fee_per_share": "0.01",
                "execution_latency_ms": 0
            }
        }),
    )
    .await;

    assert_eq!(result["source"], "paper", "{result}");
    let data = &result["data"];
    assert_eq!(data["bars"], 12);
    assert!(data["fills"].as_u64().unwrap() >= 2, "{result}");
    assert_eq!(data["assumptions"]["quoteModel"], "candle-bbo-v1");
    assert!(data["benchmarkReturn"].is_number(), "{result}");

    // Explicit signal backtest also runs offline.
    let signals_res = call(
        &server,
        "run_backtest",
        json!({
            "symbols": ["MSFT"],
            "candles": {
                "MSFT": [
                    mk_bar(base, 100.0, 101.0, 99.0, 100.5, 10_000),
                    mk_bar(base + 60_000, 101.0, 104.0, 100.5, 103.0, 10_000),
                    mk_bar(base + 120_000, 103.0, 106.0, 102.5, 105.0, 10_000)
                ]
            },
            "starting_cash": "10000",
            "strategy": {
                "kind": "signals",
                "orders": [
                    {"symbol": "MSFT", "at_ms": base, "side": "BUY", "quantity": "5"},
                    {"symbol": "MSFT", "at_ms": base + 60_000, "side": "SELL", "quantity": "5"}
                ]
            },
            "simulation": {"execution_latency_ms": 0}
        }),
    )
    .await;
    assert_eq!(signals_res["data"]["fills"], 2, "{signals_res}");
    assert_eq!(signals_res["data"]["roundTripsTotal"], 1, "{signals_res}");
}

#[tokio::test]
async fn market_data_backtest_fetches_candles_from_rest() {
    let rest = MockServer::start().await;
    let base = 1_767_625_200_000_i64;
    Mock::given(path("/marketdata/v1/pricehistory"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "symbol": "SPY",
            "empty": false,
            "candles": [
                mk_bar(base, 500.0, 501.0, 499.0, 500.5, 50_000),
                mk_bar(base + 60_000, 500.5, 502.0, 500.0, 501.5, 50_000),
                mk_bar(base + 120_000, 501.5, 503.0, 501.0, 502.5, 50_000)
            ]
        })))
        .mount(&rest)
        .await;
    let (server, _dir) = common::mocked_server(&rest).await;

    let res = call(
        &server,
        "run_backtest",
        json!({
            "symbols": ["SPY"],
            "history": {"periodType": "day", "period": 1, "frequencyType": "minute", "frequency": 1},
            "strategy": {"kind": "buy_and_hold", "position_size": "2"},
            "simulation": {"execution_latency_ms": 0}
        }),
    )
    .await;
    assert_eq!(res["source"], "paper", "{res}");
    assert_eq!(res["data"]["bars"], 3, "{res}");
    assert_eq!(res["data"]["fills"], 1, "{res}");
}

#[tokio::test]
async fn stream_wait_bounds_timeout_and_times_out_cleanly() {
    let (server, _dir) = plain_server();
    let empty = call(
        &server,
        "stream_wait",
        json!({"service": "LEVELONE_EQUITIES", "timeout_ms": 20}),
    )
    .await;
    assert_eq!(empty["source"], "stream_cache", "{empty}");
    assert_eq!(empty["data"]["timedOut"], true, "{empty}");
    assert_eq!(empty["data"]["count"], 0);

    let too_long = call(
        &server,
        "stream_wait",
        json!({"service": "LEVELONE_EQUITIES", "timeout_ms": 60_000}),
    )
    .await;
    assert_eq!(too_long["error"]["code"], "invalid_arguments", "{too_long}");
}

fn minute_bars(base: i64, n: usize) -> Vec<Value> {
    (0..n)
        .map(|i| {
            let p = 100.0 + (i % 7) as f64;
            mk_bar(base + (i as i64) * 60_000, p, p + 0.5, p - 0.5, p, 10_000)
        })
        .collect()
}

#[tokio::test]
async fn signals_off_a_bar_or_off_the_run_symbols_are_refused_naming_the_first() {
    let (server, _dir) = plain_server();
    let base = 1_767_625_200_000_i64;
    let run = |orders: Value| {
        call(
            &server,
            "run_backtest",
            json!({
                "symbols": ["MSFT"],
                "candles": {"MSFT": minute_bars(base, 3)},
                "strategy": {"kind": "signals", "orders": orders},
                "simulation": {"execution_latency_ms": 0}
            }),
        )
    };

    let off_bar = run(json!([
        {"symbol": "MSFT", "at_ms": base, "side": "BUY", "quantity": "1"},
        {"symbol": "MSFT", "at_ms": base + 30_000, "side": "SELL", "quantity": "1"},
        {"symbol": "MSFT", "at_ms": base + 1, "side": "SELL", "quantity": "1"}
    ]))
    .await;
    assert_eq!(off_bar["error"]["code"], "invalid_arguments", "{off_bar}");
    let message = off_bar["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("signals[1] (MSFT at_ms "), "{message}");

    let other_symbol = run(json!([
        {"symbol": "MSFT", "at_ms": base, "side": "BUY", "quantity": "1"},
        {"symbol": "aapl", "at_ms": base, "side": "BUY", "quantity": "1"}
    ]))
    .await;
    assert_eq!(
        other_symbol["error"]["code"], "invalid_arguments",
        "{other_symbol}"
    );
    let message = other_symbol["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("signals[1] names AAPL"), "{message}");

    let too_many: Vec<Value> = (0..10_001)
        .map(|_| json!({"symbol": "MSFT", "at_ms": base, "side": "BUY", "quantity": "1"}))
        .collect();
    let capped = run(json!(too_many)).await;
    assert_eq!(capped["error"]["code"], "invalid_arguments", "{capped}");
}

#[tokio::test]
async fn simulation_settings_the_paper_venue_refuses_are_invalid_arguments() {
    let (server, _dir) = plain_server();
    let base = 1_767_625_200_000_i64;
    let run = |simulation: Value| {
        call(
            &server,
            "run_backtest",
            json!({
                "symbols": ["MSFT"],
                "candles": {"MSFT": minute_bars(base, 3)},
                "strategy": {"kind": "buy_and_hold", "position_size": "1"},
                "simulation": simulation
            }),
        )
    };
    for (simulation, field) in [
        (json!({"fee_per_share": "-1"}), "fee_per_share"),
        (json!({"sell_fee_bps": "101"}), "sell_fee_bps"),
        (
            json!({"execution_latency_ms": 60_001}),
            "execution_latency_ms",
        ),
    ] {
        let refused = run(simulation).await;
        assert_eq!(refused["error"]["code"], "invalid_arguments", "{refused}");
        assert_eq!(refused["error"]["disposition"], "fix_arguments");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(field), "{message}");
    }
    // A combination only the venue checks (a collar narrower than the
    // slippage) is the caller's to fix too, not an internal failure.
    let narrow = run(json!({"slippage_bps": "10", "market_collar_bps": "5"})).await;
    assert_eq!(narrow["error"]["code"], "invalid_arguments", "{narrow}");
    assert!(
        narrow["error"]["message"]
            .as_str()
            .unwrap()
            .contains("refused the simulation settings"),
        "{narrow}"
    );

    let rich = call(
        &server,
        "run_backtest",
        json!({
            "symbols": ["MSFT"],
            "candles": {"MSFT": minute_bars(base, 3)},
            "starting_cash": "1000000000001",
            "strategy": {"kind": "buy_and_hold", "position_size": "1"}
        }),
    )
    .await;
    assert_eq!(rich["error"]["code"], "invalid_arguments", "{rich}");
}

#[tokio::test]
async fn a_run_over_the_total_bar_cap_across_symbols_is_refused() {
    let (server, _dir) = plain_server();
    let base = 1_767_625_200_000_i64;
    // Five symbols at 20 001 bars each: under the per-symbol cap, over the
    // total.
    let symbols = ["A", "B", "C", "D", "E"];
    let bars = minute_bars(base, 20_001);
    let candles: serde_json::Map<String, Value> = symbols
        .iter()
        .map(|s| ((*s).to_owned(), json!(bars)))
        .collect();
    let refused = call(
        &server,
        "run_backtest",
        json!({
            "symbols": symbols,
            "candles": candles,
            "strategy": {"kind": "buy_and_hold"}
        }),
    )
    .await;
    assert_eq!(refused["error"]["code"], "invalid_arguments", "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("max is 100000"),
        "{refused}"
    );
}

#[tokio::test]
async fn stream_wait_takes_one_cursor_and_a_bounded_key_list() {
    let (server, _dir) = plain_server();
    let first = call(
        &server,
        "stream_wait",
        json!({"service": "LEVELONE_EQUITIES", "timeout_ms": 10}),
    )
    .await;
    let revision = first["data"]["revision"].as_u64().expect("a revision");
    let resumed = call(
        &server,
        "stream_wait",
        json!({"service": "LEVELONE_EQUITIES", "timeout_ms": 10, "after_revision": revision}),
    )
    .await;
    assert_eq!(resumed["data"]["timedOut"], true, "{resumed}");
    assert_eq!(resumed["data"]["revision"], revision);

    let both = call(
        &server,
        "stream_wait",
        json!({"service": "LEVELONE_EQUITIES", "timeout_ms": 10,
               "after_revision": 0, "after_timestamp_ms": 0}),
    )
    .await;
    assert_eq!(both["error"]["code"], "invalid_arguments", "{both}");

    let keys: Vec<String> = (0..1001).map(|i| format!("K{i}")).collect();
    let too_many = call(
        &server,
        "stream_wait",
        json!({"service": "LEVELONE_EQUITIES", "timeout_ms": 10, "keys": keys}),
    )
    .await;
    assert_eq!(too_many["error"]["code"], "invalid_arguments", "{too_many}");
}
