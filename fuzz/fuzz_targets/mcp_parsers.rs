//! Control-plane query/projection/order-status parsers, host/loopback checks,
//! and performance analytics ratio finiteness invariants.
#![no_main]
use libfuzzer_sys::fuzz_target;
use rustyschwab::performance::{EquityPoint, Fill, PerformanceOptions, analyze};
use rustyschwab_control::{
    net::{is_loopback_host, parse_allowed_hosts},
    order_status::OrderStatusReport,
    projection,
    query::{Bound, FlexibleTime, OrdersQuery, PriceHistoryQuery, TransactionsQuery},
};
use rustyschwab_types::{
    accounts::Account,
    market_data::{OptionChainResponse, PriceHistoryResponse, QuotesResponse},
    trading::{Order, Transaction},
};
use serde_json::Value;

fn assert_finite_opt(val: Option<f64>, name: &str) {
    if let Some(v) = val {
        assert!(v.is_finite(), "performance::{name} was non-finite: {v}");
    }
}

fn check_performance(payload: &[u8]) {
    let Ok(root) = serde_json::from_slice::<Value>(payload) else {
        return;
    };
    let (Some(fills), Some(equity), Some(options)) = (
        root.get("fills")
            .and_then(|v| serde_json::from_value::<Vec<Fill>>(v.clone()).ok()),
        root.get("equity")
            .and_then(|v| serde_json::from_value::<Vec<EquityPoint>>(v.clone()).ok()),
        root.get("options")
            .and_then(|v| serde_json::from_value::<PerformanceOptions>(v.clone()).ok()),
    ) else {
        return;
    };
    if let Ok(report) = analyze(&fills, &equity, &options) {
        assert!(
            report.net_return.is_finite(),
            "net_return non-finite: {}",
            report.net_return
        );
        assert!(
            report.max_drawdown.is_finite(),
            "max_drawdown non-finite: {}",
            report.max_drawdown
        );
        assert_finite_opt(report.annualized_return, "annualized_return");
        assert_finite_opt(report.volatility, "volatility");
        assert_finite_opt(report.sharpe, "sharpe");
        assert_finite_opt(report.sortino, "sortino");
        assert_finite_opt(report.calmar, "calmar");
        assert_finite_opt(report.benchmark_return, "benchmark_return");
        assert_finite_opt(report.excess_return, "excess_return");
        assert_finite_opt(report.trades.win_rate, "trades.win_rate");
        assert_finite_opt(report.trades.profit_factor, "trades.profit_factor");
        for point in &report.daily {
            assert_finite_opt(point.daily_return, "daily.daily_return");
        }
        for (sym, entry) in &report.symbols {
            assert_finite_opt(entry.trades.win_rate, sym);
            assert_finite_opt(entry.trades.profit_factor, sym);
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, payload)) = data.split_first() else {
        return;
    };
    match selector % 5 {
        0 => {
            let _ = serde_json::from_slice::<OrdersQuery>(payload);
            let _ = serde_json::from_slice::<TransactionsQuery>(payload);
            let _ = serde_json::from_slice::<PriceHistoryQuery>(payload);
            if let Ok(t) = serde_json::from_slice::<FlexibleTime>(payload) {
                let _ = t.resolve(Bound::Start);
                let _ = t.resolve(Bound::End);
            }
        }
        1 => {
            if let Ok(history) = serde_json::from_slice::<PriceHistoryResponse>(payload) {
                let _ = projection::candles(history);
            }
            if let Ok(chain) = serde_json::from_slice::<OptionChainResponse>(payload) {
                let _ = projection::option_contracts(chain);
            }
            if let Ok(account) = serde_json::from_slice::<Account>(payload) {
                let _ = projection::positions(account);
            }
            if let Ok(quotes) = serde_json::from_slice::<QuotesResponse>(payload) {
                let _ = projection::quotes_summary(quotes);
            }
            if let Ok(orders) = serde_json::from_slice::<Vec<Order>>(payload) {
                let _ = projection::orders_summary(orders);
            }
            if let Ok(txs) = serde_json::from_slice::<Vec<Transaction>>(payload) {
                let _ = projection::transactions_summary(txs);
            }
        }
        2 => {
            if let Ok(s) = std::str::from_utf8(payload) {
                let _ = parse_allowed_hosts(Some(s));
                let _ = is_loopback_host(s);
                for line in s.lines().take(16) {
                    let _ = is_loopback_host(line.trim());
                }
            }
        }
        3 => check_performance(payload),
        _ => {
            if let Ok(order) = serde_json::from_slice::<Order>(payload) {
                let _ = OrderStatusReport::of(order);
            }
        }
    }
});
