//! Sandboxed paper backtesting engine for `run_backtest`.
//!
//! Runs declarative strategies (`sma_crossover`, `rsi_mean_reversion`,
//! `breakout`, `buy_and_hold`, or explicit `signals`) over either inline OHLCV
//! candles or Schwab price history using the SDK's replay-clock `PaperBroker`,
//! the `candle-bbo-v1` synthetic quote model (`SyntheticBbo`), and
//! `rustyschwab::performance::analyze`. Every run uses an isolated temporary
//! SQLite state file and never reads or modifies any live account or durable
//! paper store.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use rustyschwab::paper::synthetic::{
    SYNTHETIC_MODEL, SyntheticBbo, regular_hours as is_regular_hours,
};
use rustyschwab::paper::{
    MODEL_VERSION, PaperAccountConfig, PaperBroker, PaperClockMode, PaperConfig, PaperOrderStatus,
};
use rustyschwab::performance::{self, EquityPoint, Fill, PerformanceOptions, Side};
use rustyschwab::risk::PortfolioLimits;
use rustyschwab_types::common::{DecimalString, exact_decimal};
use rustyschwab_types::market_data::{Candle, FrequencyType, PeriodType, PriceHistoryResponse};
use rustyschwab_types::trading::{OrderDuration, OrderInstruction, OrderRequest, OrderRequestLeg};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::backend::Backend;
use crate::contract::{self, Source, ToolFailure};
use crate::query::{FlexibleTime, PriceHistoryQuery};

const ACCOUNT: &str = "paper-backtest";
const MAX_SYMBOLS: usize = 16;
const MAX_BARS_PER_SYMBOL: usize = 25_000;
/// Bars across every symbol of one run: the replay costs a venue snapshot
/// per bar time and four synthetic quotes per bar, so this bounds the work.
const MAX_TOTAL_BARS: usize = 100_000;
/// Explicit `signals` orders in one run.
const MAX_SIGNALS: usize = 10_000;
/// Wall-clock time the replay may take before the run is refused. A release
/// build replays a bar time in about 0.15 ms, so [`MAX_TOTAL_BARS`] binds
/// long before this does; it is a backstop against a slow or contended disk
/// (each bar time is two durable SQLite commits) holding the server for
/// minutes, and returns a clear refusal before a typical client gives up.
const REPLAY_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);
const MAX_REJECTIONS_RECORDED: usize = 20;
const MAX_BATCH: usize = 10_000;
/// Cap concurrent sandboxed backtest runs to bound disk, SQLite, and CPU usage.
static BACKTEST_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// One OHLCV candle for inline backtests (`datetime` in epoch milliseconds).
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BacktestCandle {
    pub datetime: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: i64,
}

impl BacktestCandle {
    fn into_candle(self) -> Result<Candle, ToolFailure> {
        let prices = [self.open, self.high, self.low, self.close];
        if prices.iter().any(|p| !p.is_finite() || *p <= 0.0) || self.volume < 0 {
            return Err(ToolFailure::invalid_arguments(format!(
                "Invalid candle at {}: prices must be finite and positive, volume non-negative",
                self.datetime
            )));
        }
        if self.high < self.low
            || self.high < self.open
            || self.high < self.close
            || self.low > self.open
            || self.low > self.close
        {
            return Err(ToolFailure::invalid_arguments(format!(
                "Invalid OHLC invariants at {}: require low <= open, close <= high",
                self.datetime
            )));
        }
        Ok(Candle::new(
            self.datetime,
            self.open,
            self.high,
            self.low,
            self.close,
            self.volume,
        ))
    }
}

/// Optional Schwab price-history window when fetching bars across `symbols`.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BacktestHistoryOptions {
    #[serde(default, alias = "period_type")]
    pub period_type: Option<PeriodType>,
    #[serde(default)]
    pub period: Option<i32>,
    #[serde(default, alias = "frequency_type")]
    pub frequency_type: Option<FrequencyType>,
    #[serde(default)]
    pub frequency: Option<i32>,
    #[serde(default, alias = "start_date")]
    pub start_date: Option<FlexibleTime>,
    #[serde(default, alias = "end_date")]
    pub end_date: Option<FlexibleTime>,
    #[serde(default, alias = "need_extended_hours_data")]
    pub need_extended_hours_data: Option<bool>,
}

/// Simulation knobs matching `rustyschwab.trader.Simulation` and the paper venue.
#[derive(Debug, Default, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct BacktestSimulation {
    pub candle_ms: Option<i64>,
    #[serde(default, deserialize_with = "exact_decimal::option::deserialize")]
    #[schemars(with = "Option<DecimalString>")]
    pub spread_bps: Option<Decimal>,
    #[serde(default, deserialize_with = "exact_decimal::option::deserialize")]
    #[schemars(with = "Option<DecimalString>")]
    pub participation_bps: Option<Decimal>,
    #[serde(default, deserialize_with = "exact_decimal::option::deserialize")]
    #[schemars(with = "Option<DecimalString>")]
    pub slippage_bps: Option<Decimal>,
    #[serde(default, deserialize_with = "exact_decimal::option::deserialize")]
    #[schemars(with = "Option<DecimalString>")]
    pub fee_per_share: Option<Decimal>,
    #[serde(default, deserialize_with = "exact_decimal::option::deserialize")]
    #[schemars(with = "Option<DecimalString>")]
    pub fee_bps: Option<Decimal>,
    #[serde(default, deserialize_with = "exact_decimal::option::deserialize")]
    #[schemars(with = "Option<DecimalString>")]
    pub sell_fee_bps: Option<Decimal>,
    #[serde(default, deserialize_with = "exact_decimal::option::deserialize")]
    #[schemars(with = "Option<DecimalString>")]
    pub sell_fee_per_share: Option<Decimal>,
    #[serde(default, deserialize_with = "exact_decimal::option::deserialize")]
    #[schemars(with = "Option<DecimalString>")]
    pub market_collar_bps: Option<Decimal>,
    pub execution_latency_ms: Option<i64>,
    pub regular_hours_only: Option<bool>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SignalSide {
    Buy,
    Sell,
}

/// An explicit order signal aligned to a candle timestamp (`at_ms`).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct BacktestSignal {
    pub symbol: String,
    pub at_ms: i64,
    pub side: SignalSide,
    #[serde(deserialize_with = "exact_decimal::deserialize")]
    #[schemars(with = "DecimalString")]
    pub quantity: Decimal,
    #[serde(default, deserialize_with = "exact_decimal::option::deserialize")]
    #[schemars(with = "Option<DecimalString>")]
    pub limit_price: Option<Decimal>,
}

/// Declarative, deterministic strategy executed at the close of each bar so
/// orders fill no earlier than the next bar's quotes (no lookahead bias).
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BacktestStrategy {
    /// Buy `position_size` shares when fast SMA > slow SMA and flat; sell all when fast SMA < slow SMA.
    SmaCrossover {
        fast_period: usize,
        slow_period: usize,
        #[serde(deserialize_with = "exact_decimal::deserialize")]
        #[schemars(with = "DecimalString")]
        position_size: Decimal,
    },
    /// Buy `position_size` shares when Wilder RSI <= `oversold` and flat; sell all when RSI >= `overbought`.
    RsiMeanReversion {
        period: usize,
        #[serde(deserialize_with = "exact_decimal::deserialize")]
        #[schemars(with = "DecimalString")]
        oversold: Decimal,
        #[serde(deserialize_with = "exact_decimal::deserialize")]
        #[schemars(with = "DecimalString")]
        overbought: Decimal,
        #[serde(deserialize_with = "exact_decimal::deserialize")]
        #[schemars(with = "DecimalString")]
        position_size: Decimal,
    },
    /// Donchian channel breakout: buy when close > prior `lookback` highs; sell when close < prior lows.
    Breakout {
        lookback: usize,
        exit_lookback: Option<usize>,
        #[serde(deserialize_with = "exact_decimal::deserialize")]
        #[schemars(with = "DecimalString")]
        position_size: Decimal,
    },
    /// Buy on the first bar (fixed `position_size` or maximum whole shares within 90% of cash per symbol) and hold.
    BuyAndHold {
        #[serde(default, deserialize_with = "exact_decimal::option::deserialize")]
        #[schemars(with = "Option<DecimalString>")]
        position_size: Option<Decimal>,
    },
    /// Explicit signal schedule fired after the matching bar closes.
    Signals { orders: Vec<BacktestSignal> },
}

/// Exact decimal argument deserialized via `exact_decimal` with `DecimalString` schema.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(transparent)]
pub struct DecimalParam(#[serde(deserialize_with = "exact_decimal::deserialize")] pub Decimal);

impl JsonSchema for DecimalParam {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        DecimalString::schema_name()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        DecimalString::json_schema(generator)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BacktestRequest {
    pub symbols: Vec<String>,
    pub strategy: BacktestStrategy,
    #[serde(default)]
    pub history: Option<BacktestHistoryOptions>,
    #[serde(default)]
    pub candles: Option<BTreeMap<String, Vec<BacktestCandle>>>,
    #[serde(
        default,
        alias = "starting_cash",
        deserialize_with = "exact_decimal::option::deserialize"
    )]
    #[schemars(with = "Option<DecimalString>")]
    pub starting_cash: Option<Decimal>,
    #[serde(default)]
    pub simulation: Option<BacktestSimulation>,
}

fn decimal_f64(value: f64) -> Option<Decimal> {
    Decimal::from_f64(value).map(|d| d.round_dp(6).normalize())
}

fn normalize_symbols(raw: &[String]) -> Result<Vec<String>, ToolFailure> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in raw {
        let sym = s.trim().to_ascii_uppercase();
        if sym.is_empty() {
            return Err(ToolFailure::invalid_arguments(
                "Backtest symbols must not be blank",
            ));
        }
        if seen.insert(sym.clone()) {
            out.push(sym);
        }
    }
    if out.is_empty() || out.len() > MAX_SYMBOLS {
        return Err(ToolFailure::invalid_arguments(format!(
            "symbols must contain 1 to {MAX_SYMBOLS} entries"
        )));
    }
    Ok(out)
}

fn validate_strategy(strategy: &BacktestStrategy) -> Result<(), ToolFailure> {
    let positive_whole = |q: Decimal, label: &str| -> Result<(), ToolFailure> {
        if q <= Decimal::ZERO || !q.fract().is_zero() {
            return Err(ToolFailure::invalid_arguments(format!(
                "{label} must be a positive whole share count"
            )));
        }
        Ok(())
    };
    match strategy {
        BacktestStrategy::SmaCrossover {
            fast_period,
            slow_period,
            position_size,
        } => {
            if *fast_period == 0 || *fast_period >= *slow_period || *slow_period > 500 {
                return Err(ToolFailure::invalid_arguments(
                    "sma_crossover requires 1 <= fast_period < slow_period <= 500",
                ));
            }
            positive_whole(*position_size, "position_size")?;
        }
        BacktestStrategy::RsiMeanReversion {
            period,
            oversold,
            overbought,
            position_size,
        } => {
            if *period < 2 || *period > 200 {
                return Err(ToolFailure::invalid_arguments(
                    "rsi_mean_reversion requires 2 <= period <= 200",
                ));
            }
            if *oversold <= Decimal::ZERO
                || *oversold >= *overbought
                || *overbought >= Decimal::from(100)
            {
                return Err(ToolFailure::invalid_arguments(
                    "rsi_mean_reversion requires 0 < oversold < overbought < 100",
                ));
            }
            positive_whole(*position_size, "position_size")?;
        }
        BacktestStrategy::Breakout {
            lookback,
            exit_lookback,
            position_size,
        } => {
            if *lookback < 2 || *lookback > 500 {
                return Err(ToolFailure::invalid_arguments(
                    "breakout requires 2 <= lookback <= 500",
                ));
            }
            if let Some(exit) = exit_lookback
                && (*exit < 1 || *exit > 500)
            {
                return Err(ToolFailure::invalid_arguments(
                    "breakout exit_lookback must be between 1 and 500",
                ));
            }
            positive_whole(*position_size, "position_size")?;
        }
        BacktestStrategy::BuyAndHold { position_size } => {
            if let Some(q) = position_size {
                positive_whole(*q, "position_size")?;
            }
        }
        BacktestStrategy::Signals { orders } => {
            if orders.len() > MAX_SIGNALS {
                return Err(ToolFailure::invalid_arguments(format!(
                    "signals has {} orders; max is {MAX_SIGNALS}",
                    orders.len()
                )));
            }
            for signal in orders {
                if signal.symbol.trim().is_empty() {
                    return Err(ToolFailure::invalid_arguments(
                        "signal symbol must not be blank",
                    ));
                }
                positive_whole(signal.quantity, "signal.quantity")?;
                if let Some(limit) = signal.limit_price
                    && limit <= Decimal::ZERO
                {
                    return Err(ToolFailure::invalid_arguments(
                        "signal.limit_price must be positive",
                    ));
                }
            }
        }
    }
    Ok(())
}

fn infer_candle_ms(
    explicit: Option<i64>,
    history: Option<&BacktestHistoryOptions>,
    histories: &[PriceHistoryResponse],
) -> i64 {
    if let Some(ms) = explicit {
        return ms;
    }
    if let Some(hist) = history {
        let freq = i64::from(hist.frequency.unwrap_or(1).max(1));
        match hist.frequency_type {
            Some(FrequencyType::Minute) => return 60_000 * freq,
            Some(FrequencyType::Daily) => return 86_400_000,
            Some(FrequencyType::Weekly) => return 7 * 86_400_000,
            Some(FrequencyType::Monthly) => return 30 * 86_400_000,
            None => match hist.period_type {
                Some(PeriodType::Day) | None => return 60_000 * freq,
                Some(PeriodType::Month) | Some(PeriodType::Year) | Some(PeriodType::Ytd) => {
                    return 86_400_000;
                }
                Some(_) => return 60_000 * freq,
            },
            _ => {}
        }
    }
    histories
        .iter()
        .filter_map(|h| {
            h.candles
                .windows(2)
                .filter_map(|w| {
                    let delta = w[1].datetime.checked_sub(w[0].datetime)?;
                    (delta > 0).then_some(delta)
                })
                .min()
        })
        .min()
        .unwrap_or(60_000)
}

/// Wilder's RSI over a symbol's closes, updated one close at a time: the
/// first `period` changes are averaged, then each later change is smoothed
/// in with weight `1 / period`. Each update is constant time, and the value
/// is bit-for-bit what recomputing over the whole history gives.
#[derive(Debug, Default, Clone)]
struct Rsi {
    prev_close: Option<f64>,
    /// Changes seen so far.
    changes: usize,
    /// The sum of gains and losses while warming up, then their averages.
    gain: f64,
    loss: f64,
}

impl Rsi {
    /// Take the next close; the RSI once `period` changes have been seen.
    fn push(&mut self, close: f64, period: usize) -> Option<Decimal> {
        let prev = self.prev_close.replace(close)?;
        let delta = close - prev;
        let (up, down) = (delta.max(0.0), (-delta).max(0.0));
        self.changes += 1;
        let n = period as f64;
        if self.changes < period {
            self.gain += up;
            self.loss += down;
            return None;
        }
        if self.changes == period {
            self.gain = (self.gain + up) / n;
            self.loss = (self.loss + down) / n;
        } else {
            self.gain = (self.gain * (period - 1) as f64 + up) / n;
            self.loss = (self.loss * (period - 1) as f64 + down) / n;
        }
        let val = if self.loss == 0.0 {
            if self.gain == 0.0 { 50.0 } else { 100.0 }
        } else {
            let rs = self.gain / self.loss;
            100.0 - (100.0 / (1.0 + rs))
        };
        decimal_f64(val)
    }
}

#[derive(Default)]
struct SymbolHistory {
    closes: Vec<f64>,
    highs: Vec<f64>,
    lows: Vec<f64>,
    rsi: Rsi,
    /// The RSI as of the latest close, once warmed up.
    rsi_value: Option<Decimal>,
}

/// Every signal must name one of the run's symbols; the strategy itself
/// was checked by [`validate_strategy`].
fn validate_signal_symbols(
    strategy: &BacktestStrategy,
    symbols: &[String],
) -> Result<(), ToolFailure> {
    let BacktestStrategy::Signals { orders } = strategy else {
        return Ok(());
    };
    for (i, signal) in orders.iter().enumerate() {
        let symbol = signal.symbol.trim().to_ascii_uppercase();
        if !symbols.contains(&symbol) {
            return Err(ToolFailure::invalid_arguments(format!(
                "signals[{i}] names {symbol}, which is not among the run's symbols"
            )));
        }
    }
    Ok(())
}

/// Every signal's `at_ms` must be the open time of one of its symbol's
/// replayed bars (after any regular-hours filter); a signal that would
/// never fire is refused rather than ignored.
fn validate_signal_times(
    strategy: &BacktestStrategy,
    bar_times: &HashMap<&str, HashSet<i64>>,
) -> Result<(), ToolFailure> {
    let BacktestStrategy::Signals { orders } = strategy else {
        return Ok(());
    };
    for (i, signal) in orders.iter().enumerate() {
        let symbol = signal.symbol.trim().to_ascii_uppercase();
        if !bar_times
            .get(symbol.as_str())
            .is_some_and(|times| times.contains(&signal.at_ms))
        {
            return Err(ToolFailure::invalid_arguments(format!(
                "signals[{i}] ({symbol} at_ms {}) does not match the open time of any replayed \
                 {symbol} bar; use a candle `datetime` (regular-hours bars only when \
                 regular_hours_only applies)",
                signal.at_ms
            )));
        }
    }
    Ok(())
}

/// The largest `candle_ms` accepted by [`SyntheticBbo`]: 31 days.
const MAX_CANDLE_MS: i64 = 31 * 86_400_000;

/// The venue's bounds on the simulation knobs, checked here so a refusal
/// names the field. [`PaperBroker::open`] enforces the same bounds.
fn validate_simulation(sim: &BacktestSimulation) -> Result<(), ToolFailure> {
    let within = |value: Option<Decimal>, name: &str, max: i64| -> Result<(), ToolFailure> {
        match value {
            Some(v) if v < Decimal::ZERO || v > Decimal::from(max) => {
                Err(ToolFailure::invalid_arguments(format!(
                    "simulation.{name} must be between 0 and {max}"
                )))
            }
            _ => Ok(()),
        }
    };
    if let Some(ms) = sim.candle_ms
        && !(4..=MAX_CANDLE_MS).contains(&ms)
    {
        return Err(ToolFailure::invalid_arguments(format!(
            "simulation.candle_ms must be between 4 and {MAX_CANDLE_MS}"
        )));
    }
    within(sim.spread_bps, "spread_bps", 1000)?;
    within(sim.participation_bps, "participation_bps", 10_000)?;
    within(sim.slippage_bps, "slippage_bps", 100)?;
    within(sim.market_collar_bps, "market_collar_bps", 1000)?;
    within(sim.fee_per_share, "fee_per_share", 1)?;
    within(sim.fee_bps, "fee_bps", 1000)?;
    within(sim.sell_fee_bps, "sell_fee_bps", 100)?;
    within(sim.sell_fee_per_share, "sell_fee_per_share", 1)?;
    if let Some(ms) = sim.execution_latency_ms
        && !(0..=60_000).contains(&ms)
    {
        return Err(ToolFailure::invalid_arguments(
            "simulation.execution_latency_ms must be between 0 and 60000",
        ));
    }
    Ok(())
}

fn check_unique_timestamps(symbol: &str, bars: &[Candle]) -> Result<(), ToolFailure> {
    if let Some(pair) = bars.windows(2).find(|w| w[0].datetime == w[1].datetime) {
        return Err(ToolFailure::invalid_arguments(format!(
            "{symbol} has duplicate candle timestamp {}",
            pair[0].datetime
        )));
    }
    Ok(())
}

/// The largest starting cash the paper venue accepts.
fn max_starting_cash() -> Decimal {
    Decimal::from(1_000_000_000_000_i64)
}

pub async fn run(backend: &Backend, request: BacktestRequest) -> Result<Value, ToolFailure> {
    run_with_slots(backend, request, REPLAY_BUDGET, &BACKTEST_SLOTS).await
}

async fn run_with_slots(
    backend: &Backend,
    request: BacktestRequest,
    budget: std::time::Duration,
    slots: &tokio::sync::Semaphore,
) -> Result<Value, ToolFailure> {
    let Ok(_permit) = slots.try_acquire() else {
        return Err(ToolFailure::new(
            contract::FailureCode::RateLimited,
            "Too many concurrent backtests; wait for a running backtest to finish",
        ));
    };
    run_within(backend, request, budget).await
}

/// [`run`] with the replay refused once it has taken longer than `budget`.
async fn run_within(
    backend: &Backend,
    request: BacktestRequest,
    budget: std::time::Duration,
) -> Result<Value, ToolFailure> {
    let symbols = normalize_symbols(&request.symbols)?;
    validate_strategy(&request.strategy)?;
    validate_signal_symbols(&request.strategy, &symbols)?;
    if let Some(sim) = &request.simulation {
        validate_simulation(sim)?;
    }
    let starting_cash = request.starting_cash.unwrap_or(Decimal::from(100_000));
    if starting_cash <= Decimal::ZERO || starting_cash > max_starting_cash() {
        return Err(ToolFailure::invalid_arguments(format!(
            "starting_cash must be positive and at most {}",
            max_starting_cash()
        )));
    }
    let total_bars_exceeded = |total: usize| {
        ToolFailure::invalid_arguments(format!(
            "The run has {total} candles across its symbols; max is {MAX_TOTAL_BARS}. Use \
             fewer symbols, a shorter window or a coarser frequency"
        ))
    };
    let mut total_bars = 0_usize;

    if request.candles.is_some() && request.history.is_some() {
        return Err(ToolFailure::invalid_arguments(
            "Provide either `candles` or `history`, not both",
        ));
    }
    let mut histories: Vec<PriceHistoryResponse> = Vec::with_capacity(symbols.len());
    if let Some(inline) = request.candles {
        let upper_map: BTreeMap<String, Vec<BacktestCandle>> = inline
            .into_iter()
            .map(|(k, v)| (k.trim().to_ascii_uppercase(), v))
            .collect();
        for symbol in &symbols {
            let raw = upper_map.get(symbol).ok_or_else(|| {
                ToolFailure::invalid_arguments(format!(
                    "Inline `candles` missing entries for symbol {symbol}"
                ))
            })?;
            if raw.len() > MAX_BARS_PER_SYMBOL {
                return Err(ToolFailure::invalid_arguments(format!(
                    "{symbol} has {} candles; max is {MAX_BARS_PER_SYMBOL}",
                    raw.len()
                )));
            }
            total_bars += raw.len();
            if total_bars > MAX_TOTAL_BARS {
                return Err(total_bars_exceeded(total_bars));
            }
            let mut bars: Vec<Candle> = raw
                .iter()
                .cloned()
                .map(BacktestCandle::into_candle)
                .collect::<Result<_, _>>()?;
            bars.sort_by_key(|c| c.datetime);
            check_unique_timestamps(symbol, &bars)?;
            histories.push(PriceHistoryResponse::new(symbol.clone(), bars));
        }
    } else {
        let client = backend.market_data("run_backtest")?;
        let hist = request.history.clone().unwrap_or_default();
        for symbol in &symbols {
            let query = PriceHistoryQuery {
                symbol: symbol.clone(),
                period_type: hist.period_type,
                period: hist.period,
                frequency_type: hist.frequency_type,
                frequency: hist.frequency,
                start_date: hist.start_date.clone(),
                end_date: hist.end_date.clone(),
                need_extended_hours_data: hist.need_extended_hours_data,
                need_previous_close: Some(false),
            };
            let params = query
                .into_params()
                .map_err(ToolFailure::invalid_arguments)?;
            let mut resp = client.get_price_history(&params).await?;
            resp.candles.sort_by_key(|c| c.datetime);
            check_unique_timestamps(symbol, &resp.candles)?;
            if resp.candles.len() > MAX_BARS_PER_SYMBOL {
                return Err(ToolFailure::invalid_arguments(format!(
                    "{symbol} returned {} candles; max is {MAX_BARS_PER_SYMBOL}",
                    resp.candles.len()
                )));
            }
            total_bars += resp.candles.len();
            if total_bars > MAX_TOTAL_BARS {
                return Err(total_bars_exceeded(total_bars));
            }
            histories.push(resp);
        }
    }

    let sim = request.simulation.unwrap_or_default();
    let candle_ms = infer_candle_ms(sim.candle_ms, request.history.as_ref(), &histories);
    let regular_hours_only = sim.regular_hours_only.unwrap_or(candle_ms < 86_400_000);
    let spread_bps = sim.spread_bps.unwrap_or_else(|| Decimal::from(2));
    let participation_bps = sim.participation_bps.unwrap_or_else(|| Decimal::from(1000));
    let slippage_bps = sim.slippage_bps.unwrap_or(Decimal::ZERO);
    let fee_per_share = sim.fee_per_share.unwrap_or(Decimal::ZERO);
    let fee_bps = sim.fee_bps.unwrap_or(Decimal::ZERO);
    let sell_fee_bps = sim.sell_fee_bps.unwrap_or(Decimal::ZERO);
    let sell_fee_per_share = sim.sell_fee_per_share.unwrap_or(Decimal::ZERO);
    let market_collar_bps = sim.market_collar_bps.unwrap_or_else(|| Decimal::from(500));
    let execution_latency_ms = sim.execution_latency_ms.unwrap_or(250);

    let bbo = SyntheticBbo {
        candle_ms,
        spread_bps,
        participation_bps,
        regular_hours_only,
    };
    let events = bbo.events(&histories, 1)?;
    if events.is_empty() {
        return Err(ToolFailure::invalid_arguments(
            "No candles remained after filtering; check the window or regular_hours_only",
        ));
    }

    // Index bars by timestamp so all symbols step through time together.
    let mut bars_by_time: BTreeMap<i64, Vec<(String, &Candle)>> = BTreeMap::new();
    let mut first_last: BTreeMap<String, (Decimal, Decimal)> = BTreeMap::new();
    let mut bar_times: HashMap<&str, HashSet<i64>> = HashMap::new();
    let mut bar_count = 0_usize;
    for hist in &histories {
        let kept: Vec<&Candle> = hist
            .candles
            .iter()
            .filter(|c| !regular_hours_only || is_regular_hours(c.datetime))
            .collect();
        if let (Some(first), Some(last)) = (kept.first(), kept.last())
            && let (Some(o), Some(c)) = (decimal_f64(first.open), decimal_f64(last.close))
        {
            first_last.insert(hist.symbol.clone(), (o, c));
        }
        for c in kept {
            bar_times
                .entry(hist.symbol.as_str())
                .or_default()
                .insert(c.datetime);
            bars_by_time
                .entry(c.datetime)
                .or_default()
                .push((hist.symbol.clone(), c));
        }
    }
    let times: Vec<i64> = bars_by_time.keys().copied().collect();
    if times.is_empty() {
        return Err(ToolFailure::invalid_arguments(
            "No bars to replay in the backtest window",
        ));
    }

    validate_signal_times(&request.strategy, &bar_times)?;
    drop(bar_times);
    let mut signals_by_time: BTreeMap<i64, Vec<&BacktestSignal>> = BTreeMap::new();
    if let BacktestStrategy::Signals { orders } = &request.strategy {
        for sig in orders {
            signals_by_time.entry(sig.at_ms).or_default().push(sig);
        }
    }

    let open_limits = PortfolioLimits {
        max_open_quantity: Decimal::from(1_000_000_000_i64),
        max_open_notional: Decimal::from(1_000_000_000_000_i64),
        max_position_quantity: Decimal::from(1_000_000_000_i64),
        max_snapshot_age_ms: candle_ms.clamp(5_000, 60_000),
        max_daily_loss: None,
        option_multipliers: HashMap::new(),
    };
    let mut accounts = BTreeMap::new();
    accounts.insert(
        ACCOUNT.to_owned(),
        PaperAccountConfig {
            initial_cash: starting_cash,
            limits: open_limits,
        },
    );
    let config = PaperConfig {
        model_version: MODEL_VERSION.to_owned(),
        clock: PaperClockMode::Replay,
        accounts,
        execution_latency_ms,
        cancel_latency_ms: execution_latency_ms,
        quote_max_age_ms: candle_ms.clamp(1, 60_000),
        slippage_bps,
        market_collar_bps,
        fee_per_share,
        fee_bps,
        sell_fee_bps,
        sell_fee_per_share,
        sell_fee_per_share_cap: None,
        max_working_orders: 1_000,
        settlement_required: false,
        settlement_calendar: BTreeMap::new(),
    };
    let (dir, db_path) = tokio::task::spawn_blocking(|| -> Result<_, std::io::Error> {
        let dir = tempfile::tempdir()?;
        let state_dir = dir.path().join("state");
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&state_dir)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(&state_dir)?;
        }
        let db_path = state_dir.join("backtest.sqlite3");
        Ok((dir, db_path))
    })
    .await
    .map_err(|e| ToolFailure::internal("Temporary backtest workspace task failed", e))?
    .map_err(|e| ToolFailure::internal("Temporary backtest workspace creation failed", e))?;
    // A configuration the venue refuses came from the caller's settings.
    let broker = match PaperBroker::open(db_path, config).await {
        Ok(broker) => broker,
        Err(e) => {
            let _ = tokio::task::spawn_blocking(move || drop(dir)).await;
            return Err(match e {
                rustyschwab::Error::Config(message) => ToolFailure::invalid_arguments(format!(
                    "The paper venue refused the simulation settings: {message}"
                )),
                other => other.into(),
            });
        }
    };

    let replay_result: Result<Value, ToolFailure> = async {
        let mut order_meta: HashMap<String, (String, Side)> = HashMap::new();
        let mut fills: Vec<Fill> = Vec::new();
        let mut equity_points: Vec<EquityPoint> = Vec::new();
        let mut series: BTreeMap<String, SymbolHistory> = BTreeMap::new();
        let mut bought_once: BTreeSet<String> = BTreeSet::new();
        let mut rejected_orders = 0_usize;
        let mut rejection_samples: Vec<String> = Vec::new();
        let mut marks: BTreeMap<String, Decimal> = BTreeMap::new();
        let mut ev_cursor = 0_usize;
        let mut order_seq = 0_u64;

        let collect_fills = |batch_results: Vec<rustyschwab::paper::PaperEventResult>,
                             order_meta: &HashMap<String, (String, Side)>,
                             fills: &mut Vec<Fill>| {
            for res in batch_results {
                for pf in res.fills {
                    if let Some((sym, side)) = order_meta.get(&pf.order_id) {
                        fills.push(Fill {
                            symbol: sym.clone(),
                            side: *side,
                            quantity: pf.quantity,
                            price: pf.price,
                            fee: pf.fee,
                            at_ms: pf.at_ms,
                            multiplier: Decimal::ONE,
                            order_id: Some(pf.order_id),
                            event_sequence: Some(pf.event_sequence),
                        });
                    }
                }
            }
        };

        let started = std::time::Instant::now();
        let over_budget = |done: usize| {
            ToolFailure::invalid_arguments(format!(
                "The backtest exceeded its {} ms replay budget after {done} of {} bar times; use \
             fewer symbols, a shorter window or a coarser frequency",
                budget.as_millis(),
                times.len()
            ))
        };
        for (done, at) in times.iter().enumerate() {
            if started.elapsed() > budget {
                return Err(over_budget(done));
            }
            let boundary = at.saturating_add(candle_ms);
            let batch_end = ev_cursor
                + events[ev_cursor..]
                    .iter()
                    .take_while(|ev| ev.at_ms < boundary)
                    .count();
            for chunk in events[ev_cursor..batch_end].chunks(MAX_BATCH) {
                let results = broker.apply_batch(chunk.to_vec()).await?;
                collect_fills(results, &order_meta, &mut fills);
            }
            ev_cursor = batch_end;

            let bar_list = &bars_by_time[at];
            bar_count += 1;
            for (symbol, candle) in bar_list {
                let h = series.entry(symbol.clone()).or_default();
                h.closes.push(candle.close);
                h.highs.push(candle.high);
                h.lows.push(candle.low);
                if let BacktestStrategy::RsiMeanReversion { period, .. } = &request.strategy {
                    h.rsi_value = h.rsi.push(candle.close, *period);
                }
                if let Some(close_dec) = decimal_f64(candle.close) {
                    marks.insert(symbol.clone(), close_dec);
                }
            }

            let snap = broker.snapshot(ACCOUNT).await?;
            // Use the exact same candle-close `marks` map as `PerformanceOptions.marks`
            // so the equity curve and end-of-run performance valuation never diverge.
            let mut eq = snap.ledger.cash;
            for (sym, pos) in &snap.ledger.positions {
                let mark = marks.get(sym).copied().unwrap_or(Decimal::ZERO);
                eq += pos.quantity * mark;
            }
            equity_points.push(EquityPoint {
                at_ms: boundary.saturating_sub(1),
                equity: eq,
            });

            let is_active = |status: PaperOrderStatus| status.is_open();
            let held_qty_for = |sym: &str| -> Decimal {
                snap.ledger
                    .positions
                    .get(sym)
                    .map_or(Decimal::ZERO, |p| p.quantity)
            };
            let working_buy_ids_for = |sym: &str| -> Vec<String> {
                snap.working_orders
                    .iter()
                    .filter(|o| {
                        o.status == PaperOrderStatus::Working
                            && o.request.order_leg_collection.first().is_some_and(|l| {
                                l.instrument.symbol == sym && l.instruction == OrderInstruction::Buy
                            })
                    })
                    .map(|o| o.order_id.clone())
                    .collect()
            };
            let working_sell_qty_for = |sym: &str| -> Decimal {
                snap.working_orders
                    .iter()
                    .filter(|o| {
                        is_active(o.status)
                            && o.request.order_leg_collection.first().is_some_and(|l| {
                                l.instrument.symbol == sym
                                    && l.instruction == OrderInstruction::Sell
                            })
                    })
                    .map(|o| o.remaining_quantity)
                    .sum()
            };
            let open_qty_for = |sym: &str| -> Decimal {
                let held = held_qty_for(sym);
                let working_buys: Decimal = snap
                    .working_orders
                    .iter()
                    .filter(|o| {
                        is_active(o.status)
                            && o.request.order_leg_collection.first().is_some_and(|l| {
                                l.instrument.symbol == sym && l.instruction == OrderInstruction::Buy
                            })
                    })
                    .map(|o| o.remaining_quantity)
                    .sum();
                let working_sells = working_sell_qty_for(sym);
                (held + working_buys - working_sells).max(Decimal::ZERO)
            };

            let mut desired: Vec<(String, SignalSide, Decimal, Option<Decimal>)> = Vec::new();
            let mut cancel_buys: Vec<String> = Vec::new();
            let queue_exit = |sym: &String,
                              desired: &mut Vec<(String, SignalSide, Decimal, Option<Decimal>)>,
                              cancel_buys: &mut Vec<String>| {
                cancel_buys.extend(working_buy_ids_for(sym));
                let sellable = (held_qty_for(sym) - working_sell_qty_for(sym)).max(Decimal::ZERO);
                if sellable > Decimal::ZERO {
                    desired.push((sym.clone(), SignalSide::Sell, sellable, None));
                }
            };
            match &request.strategy {
                BacktestStrategy::SmaCrossover {
                    fast_period,
                    slow_period,
                    position_size,
                } => {
                    for (symbol, _) in bar_list {
                        let closes = &series[symbol].closes;
                        if closes.len() < *slow_period {
                            continue;
                        }
                        let fast: f64 = closes[closes.len() - fast_period..].iter().sum::<f64>()
                            / *fast_period as f64;
                        let slow: f64 = closes[closes.len() - slow_period..].iter().sum::<f64>()
                            / *slow_period as f64;
                        let current = open_qty_for(symbol);
                        if fast > slow && current.is_zero() {
                            desired.push((symbol.clone(), SignalSide::Buy, *position_size, None));
                        } else if fast < slow && current > Decimal::ZERO {
                            queue_exit(symbol, &mut desired, &mut cancel_buys);
                        }
                    }
                }
                BacktestStrategy::RsiMeanReversion {
                    oversold,
                    overbought,
                    position_size,
                    ..
                } => {
                    for (symbol, _) in bar_list {
                        let Some(val) = series[symbol].rsi_value else {
                            continue;
                        };
                        let current = open_qty_for(symbol);
                        if val <= *oversold && current.is_zero() {
                            desired.push((symbol.clone(), SignalSide::Buy, *position_size, None));
                        } else if val >= *overbought && current > Decimal::ZERO {
                            queue_exit(symbol, &mut desired, &mut cancel_buys);
                        }
                    }
                }
                BacktestStrategy::Breakout {
                    lookback,
                    exit_lookback,
                    position_size,
                } => {
                    let exit_n = exit_lookback.unwrap_or(*lookback);
                    for (symbol, candle) in bar_list {
                        let h = &series[symbol];
                        let current = open_qty_for(symbol);
                        if h.highs.len() > *lookback && current.is_zero() {
                            let prior_high = h.highs
                                [h.highs.len() - 1 - lookback..h.highs.len() - 1]
                                .iter()
                                .copied()
                                .fold(f64::NEG_INFINITY, f64::max);
                            if candle.close > prior_high {
                                desired.push((
                                    symbol.clone(),
                                    SignalSide::Buy,
                                    *position_size,
                                    None,
                                ));
                            }
                        } else if h.lows.len() > exit_n && current > Decimal::ZERO {
                            let prior_low = h.lows[h.lows.len() - 1 - exit_n..h.lows.len() - 1]
                                .iter()
                                .copied()
                                .fold(f64::INFINITY, f64::min);
                            if candle.close < prior_low {
                                queue_exit(symbol, &mut desired, &mut cancel_buys);
                            }
                        }
                    }
                }
                BacktestStrategy::BuyAndHold { position_size } => {
                    let alloc = starting_cash / Decimal::from(symbols.len().max(1));
                    for (symbol, candle) in bar_list {
                        if !bought_once.insert(symbol.clone()) {
                            continue;
                        }
                        let qty = match position_size {
                            Some(q) => *q,
                            None => {
                                let Some(px) = decimal_f64(candle.close) else {
                                    continue;
                                };
                                ((alloc * Decimal::new(90, 2)) / px).floor()
                            }
                        };
                        if qty > Decimal::ZERO {
                            desired.push((symbol.clone(), SignalSide::Buy, qty, None));
                        }
                    }
                }
                BacktestStrategy::Signals { .. } => {
                    if let Some(sigs) = signals_by_time.get(at) {
                        for sig in sigs {
                            desired.push((
                                sig.symbol.trim().to_ascii_uppercase(),
                                sig.side,
                                sig.quantity,
                                sig.limit_price,
                            ));
                        }
                    }
                }
            }

            for order_id in cancel_buys {
                if let Err(err) = broker.cancel_order(ACCOUNT, &order_id).await {
                    tracing::debug!(%order_id, %err, "backtest exit buy cancellation skipped");
                }
            }
            for (symbol, side, qty, limit) in desired {
                order_seq += 1;
                let instr = match side {
                    SignalSide::Buy => OrderInstruction::Buy,
                    SignalSide::Sell => OrderInstruction::Sell,
                };
                let leg = OrderRequestLeg::equity(instr, &symbol, qty);
                let mut req = match limit {
                    Some(px) => OrderRequest::limit(leg, px),
                    None => OrderRequest::market(leg),
                };
                let duration = if candle_ms >= 86_400_000 {
                    OrderDuration::Gtc
                } else {
                    OrderDuration::Day
                };
                req = req
                    .with_duration(duration)
                    .with_tag(format!("bt-{order_seq}"));
                match broker.place_order(ACCOUNT, &req).await {
                    Ok(resp) => {
                        if let Some(order_id) = resp.order_id {
                            let perf_side = match side {
                                SignalSide::Buy => Side::Buy,
                                SignalSide::Sell => Side::Sell,
                            };
                            order_meta.insert(order_id, (symbol, perf_side));
                        }
                    }
                    Err(err) => {
                        rejected_orders += 1;
                        if rejection_samples.len() < MAX_REJECTIONS_RECORDED {
                            rejection_samples.push(format!("{symbol}: {err}"));
                        }
                    }
                }
            }
        }

        for chunk in events[ev_cursor..].chunks(MAX_BATCH) {
            if started.elapsed() > budget {
                return Err(over_budget(times.len()));
            }
            let results = broker.apply_batch(chunk.to_vec()).await?;
            collect_fills(results, &order_meta, &mut fills);
        }

        fills.sort_by_key(|f| (f.at_ms, f.event_sequence.unwrap_or(0)));
        let mut options = PerformanceOptions::new(starting_cash);
        options.marks = marks.clone();
        options.benchmark = first_last;
        let report = performance::analyze(&fills, &equity_points, &options)
            .map_err(|e| ToolFailure::internal("Backtest performance analysis failed", e))?;
        let mut out = crate::performance::report_payload(&report, true, true)?;
        out.insert("symbols".into(), json!(symbols));
        out.insert("bars".into(), json!(bar_count));
        out.insert("fills".into(), json!(fills.len()));
        out.insert("rejectedOrders".into(), json!(rejected_orders));
        if !rejection_samples.is_empty() {
            out.insert("rejectionSamples".into(), json!(rejection_samples));
        }
        out.insert("candleMs".into(), json!(candle_ms));
        out.insert("startMs".into(), json!(times[0]));
        out.insert(
            "endMs".into(),
            json!(times[times.len() - 1].saturating_add(candle_ms)),
        );
        out.insert(
            "marks".into(),
            Value::Object(
                marks
                    .into_iter()
                    .map(|(k, v)| (k, json!(v)))
                    .collect::<Map<String, Value>>(),
            ),
        );
        out.insert(
            "assumptions".into(),
            json!({
                "quoteModel": SYNTHETIC_MODEL,
                "paperModel": MODEL_VERSION,
                "regularHoursOnly": regular_hours_only,
                "spreadBps": spread_bps,
                "participationBps": participation_bps,
                "slippageBps": slippage_bps,
                "feePerShare": fee_per_share,
                "feeBps": fee_bps,
                "sellFeeBps": sell_fee_bps,
                "sellFeePerShare": sell_fee_per_share,
                "executionLatencyMs": execution_latency_ms,
            }),
        );

        contract::envelope(Source::Paper, Value::Object(out))
    }
    .await;
    drop(broker);
    let _ = tokio::task::spawn_blocking(move || drop(dir)).await;
    replay_result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The RSI as defined before it was made incremental: Wilder's
    /// smoothing recomputed over the whole close history.
    fn rsi_over_history(closes: &[f64], period: usize) -> Option<Decimal> {
        if closes.len() <= period {
            return None;
        }
        let deltas: Vec<f64> = closes.windows(2).map(|w| w[1] - w[0]).collect();
        let mut avg_gain: f64 =
            deltas[..period].iter().map(|d| d.max(0.0)).sum::<f64>() / period as f64;
        let mut avg_loss: f64 =
            deltas[..period].iter().map(|d| (-d).max(0.0)).sum::<f64>() / period as f64;
        for &d in &deltas[period..] {
            avg_gain = (avg_gain * (period - 1) as f64 + d.max(0.0)) / period as f64;
            avg_loss = (avg_loss * (period - 1) as f64 + (-d).max(0.0)) / period as f64;
        }
        let val = if avg_loss == 0.0 {
            if avg_gain == 0.0 { 50.0 } else { 100.0 }
        } else {
            100.0 - (100.0 / (1.0 + avg_gain / avg_loss))
        };
        decimal_f64(val)
    }

    #[test]
    fn incremental_rsi_equals_the_full_history_recomputation_at_every_bar() {
        let mut close = 100.0_f64;
        let mut closes = Vec::new();
        for i in 0..600_u32 {
            // A deterministic walk with flat stretches, rallies and slides.
            close += f64::from((i * 7919) % 13) / 4.0 - 1.5;
            if i % 50 < 5 {
                close = closes.last().copied().unwrap_or(close);
            }
            closes.push(close.max(1.0));
        }
        for period in [2, 3, 14, 200] {
            let mut rsi = Rsi::default();
            for n in 1..=closes.len() {
                assert_eq!(
                    rsi.push(closes[n - 1], period),
                    rsi_over_history(&closes[..n], period),
                    "period {period}, bar {n}"
                );
            }
        }
    }

    #[test]
    fn candle_spacing_inference_survives_extreme_timestamps() {
        let histories = vec![PriceHistoryResponse::new(
            "AAPL",
            vec![
                Candle::new(i64::MIN, 1.0, 1.0, 1.0, 1.0, 1),
                Candle::new(i64::MAX, 1.0, 1.0, 1.0, 1.0, 1),
                Candle::new(-5, 1.0, 1.0, 1.0, 1.0, 1),
                Candle::new(55, 1.0, 1.0, 1.0, 1.0, 1),
            ],
        )];
        assert_eq!(infer_candle_ms(None, None, &histories), 60);
    }

    #[test]
    fn more_signals_than_the_cap_are_refused() {
        let signal = BacktestSignal {
            symbol: "AAPL".into(),
            at_ms: 0,
            side: SignalSide::Buy,
            quantity: Decimal::ONE,
            limit_price: None,
        };
        let strategy = BacktestStrategy::Signals {
            orders: vec![signal; MAX_SIGNALS + 1],
        };
        let failure = validate_strategy(&strategy).unwrap_err();
        assert_eq!(failure.code, contract::FailureCode::InvalidArguments);
        assert!(
            failure.message.contains("max is 10000"),
            "{}",
            failure.message
        );
    }

    fn offline_backend(dir: &std::path::Path) -> Backend {
        let client = rustyschwab::SchwabClient::new(
            rustyschwab::config::ConfigBuilder::new()
                .oauth(rustyschwab::OAuthConfig {
                    app_key: "x".repeat(32),
                    app_secret: "y".repeat(16),
                    tokens_file: dir.join("tokens.json"),
                    ..rustyschwab::OAuthConfig::default()
                })
                .streaming(None)
                .build()
                .unwrap(),
        )
        .unwrap();
        Backend::Live(std::sync::Arc::new(client))
    }

    #[tokio::test]
    async fn a_replay_that_outruns_its_time_budget_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let backend = offline_backend(dir.path());
        let base = 1_767_625_200_000_i64;
        let candles: Vec<BacktestCandle> = (0..30)
            .map(|i| BacktestCandle {
                datetime: base + i * 60_000,
                open: 100.0,
                high: 101.0,
                low: 99.0,
                close: 100.0,
                volume: 10_000,
            })
            .collect();
        let request = || BacktestRequest {
            symbols: vec!["AAPL".into()],
            strategy: BacktestStrategy::BuyAndHold {
                position_size: None,
            },
            history: None,
            candles: Some(BTreeMap::from([("AAPL".to_owned(), candles.clone())])),
            starting_cash: None,
            simulation: None,
        };
        let failure = run_within(&backend, request(), std::time::Duration::ZERO)
            .await
            .unwrap_err();
        assert_eq!(failure.code, contract::FailureCode::InvalidArguments);
        assert!(
            failure.message.contains("replay budget"),
            "{}",
            failure.message
        );
        // The same run inside the default budget completes.
        assert!(run(&backend, request()).await.is_ok());
    }

    #[tokio::test]
    async fn validates_ohlc_duplicates_simulation_and_mutual_exclusion() {
        let dir = tempfile::tempdir().unwrap();
        let backend = offline_backend(dir.path());
        let base = 1_767_625_200_000_i64;
        let bar = |t: i64, o: f64, h: f64, l: f64, c: f64| BacktestCandle {
            datetime: t,
            open: o,
            high: h,
            low: l,
            close: c,
            volume: 10_000,
        };
        let run_inline = |candles: Vec<BacktestCandle>,
                          history: Option<BacktestHistoryOptions>,
                          simulation: Option<BacktestSimulation>| {
            let req = BacktestRequest {
                symbols: vec!["AAPL".into()],
                strategy: BacktestStrategy::BuyAndHold {
                    position_size: None,
                },
                history,
                candles: Some(BTreeMap::from([("AAPL".to_owned(), candles)])),
                starting_cash: None,
                simulation,
            };
            run(&backend, req)
        };
        // Mutual exclusion
        assert!(
            run_inline(
                vec![bar(base, 100.0, 101.0, 99.0, 100.0)],
                Some(BacktestHistoryOptions::default()),
                None,
            )
            .await
            .is_err()
        );
        // OHLC violation
        assert!(
            run_inline(vec![bar(base, 100.0, 99.0, 98.0, 99.0)], None, None)
                .await
                .is_err()
        );
        assert!(
            run_inline(vec![bar(base, 100.0, 101.0, 100.5, 100.5)], None, None)
                .await
                .is_err()
        );
        // Duplicate timestamps
        assert!(
            run_inline(
                vec![
                    bar(base, 100.0, 101.0, 99.0, 100.0),
                    bar(base, 100.0, 101.0, 99.0, 100.0),
                ],
                None,
                None,
            )
            .await
            .is_err()
        );
        // Invalid candle_ms / spread_bps / participation_bps
        for bad_sim in [
            BacktestSimulation {
                candle_ms: Some(0),
                ..Default::default()
            },
            BacktestSimulation {
                candle_ms: Some(MAX_CANDLE_MS + 1),
                ..Default::default()
            },
            BacktestSimulation {
                spread_bps: Some(Decimal::from(1001)),
                ..Default::default()
            },
            BacktestSimulation {
                participation_bps: Some(Decimal::from(-1)),
                ..Default::default()
            },
            BacktestSimulation {
                participation_bps: Some(Decimal::from(10_001)),
                ..Default::default()
            },
        ] {
            assert!(
                run_inline(
                    vec![bar(base, 100.0, 101.0, 99.0, 100.0)],
                    None,
                    Some(bad_sim),
                )
                .await
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn buy_and_hold_splits_starting_cash_equally_across_symbols() {
        let dir = tempfile::tempdir().unwrap();
        let backend = offline_backend(dir.path());
        let base = 1_767_625_200_000_i64;
        let bars = |offset: i64| {
            (0..4)
                .map(|i| BacktestCandle {
                    datetime: base + (i + offset) * 60_000,
                    open: 100.0,
                    high: 100.5,
                    low: 99.5,
                    close: 100.0,
                    volume: 100_000,
                })
                .collect::<Vec<_>>()
        };
        let req = BacktestRequest {
            symbols: vec!["AAA".into(), "BBB".into()],
            strategy: BacktestStrategy::BuyAndHold {
                position_size: None,
            },
            history: None,
            candles: Some(BTreeMap::from([
                ("AAA".to_owned(), bars(0)),
                // Staggered start: BBB enters after AAA's cash is already committed.
                ("BBB".to_owned(), bars(2)),
            ])),
            starting_cash: Some(Decimal::from(10_000)),
            simulation: Some(BacktestSimulation {
                execution_latency_ms: Some(0),
                ..Default::default()
            }),
        };
        let res = run(&backend, req).await.unwrap();
        assert_eq!(res["data"]["fills"], 2, "{res}");
        // Starting cash $10k / 2 symbols * 90% / $100 = 45 shares each (90 total).
        // With 2 bps spread (1 bp = $0.01/share half-spread), mark-to-close unrealized
        // PnL is 90 * -$0.01 = -$0.90 (vs -$0.69 if BBB saw remaining cash).
        assert_eq!(res["data"]["unrealizedPnl"], "-0.90", "{res}");
    }

    #[tokio::test]
    async fn direct_paper_broker_backtest_smoke() {
        let bbo = SyntheticBbo {
            candle_ms: 60_000,
            spread_bps: Decimal::from(2),
            participation_bps: Decimal::from(1000),
            regular_hours_only: true,
        };
        let base = 1_767_625_200_000_i64;
        let candles = vec![
            Candle::new(base, 100.0, 101.0, 99.0, 100.5, 10_000),
            Candle::new(base + 60_000, 100.5, 102.0, 100.0, 101.5, 10_000),
        ];
        let histories = vec![PriceHistoryResponse::new("AAPL", candles)];
        let events = bbo.events(&histories, 1).unwrap();
        assert!(!events.is_empty());

        let mut accounts = BTreeMap::new();
        accounts.insert(
            ACCOUNT.to_owned(),
            PaperAccountConfig {
                initial_cash: Decimal::from(10_000),
                limits: PortfolioLimits {
                    max_open_quantity: Decimal::from(1_000_000_000_i64),
                    max_open_notional: Decimal::from(1_000_000_000_000_i64),
                    max_position_quantity: Decimal::from(1_000_000_000_i64),
                    max_snapshot_age_ms: 60_000,
                    max_daily_loss: None,
                    option_multipliers: HashMap::new(),
                },
            },
        );
        let config = PaperConfig {
            model_version: MODEL_VERSION.to_owned(),
            clock: PaperClockMode::Replay,
            accounts,
            execution_latency_ms: 0,
            cancel_latency_ms: 0,
            quote_max_age_ms: 60_000,
            slippage_bps: Decimal::ZERO,
            market_collar_bps: Decimal::from(500),
            fee_per_share: Decimal::new(1, 2),
            fee_bps: Decimal::ZERO,
            sell_fee_bps: Decimal::ZERO,
            sell_fee_per_share: Decimal::ZERO,
            sell_fee_per_share_cap: None,
            max_working_orders: 1_000,
            settlement_required: false,
            settlement_calendar: BTreeMap::new(),
        };
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&state_dir)
                .unwrap();
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(&state_dir).unwrap();
        let broker = PaperBroker::open(state_dir.join("backtest.sqlite3"), config)
            .await
            .expect("open paper broker");
        broker.apply_batch(events).await.expect("apply batch");
    }

    #[tokio::test]
    async fn concurrency_semaphore_caps_parallel_backtests_at_four() {
        let dir = tempfile::tempdir().unwrap();
        let backend = offline_backend(dir.path());
        let slots = tokio::sync::Semaphore::new(4);
        assert_eq!(
            BACKTEST_SLOTS.available_permits().min(4),
            4.min(BACKTEST_SLOTS.available_permits())
        );
        let mut permits = Vec::new();
        for _ in 0..4 {
            permits.push(slots.try_acquire().unwrap());
        }
        let req = BacktestRequest {
            symbols: vec!["AAPL".into()],
            strategy: BacktestStrategy::BuyAndHold {
                position_size: None,
            },
            history: None,
            candles: Some(BTreeMap::from([(
                "AAPL".to_owned(),
                vec![BacktestCandle {
                    datetime: 1_767_625_200_000,
                    open: 100.0,
                    high: 101.0,
                    low: 99.0,
                    close: 100.0,
                    volume: 10_000,
                }],
            )])),
            starting_cash: None,
            simulation: None,
        };
        let err = run_with_slots(&backend, req, REPLAY_BUDGET, &slots)
            .await
            .unwrap_err();
        assert_eq!(err.code, contract::FailureCode::RateLimited);
        drop(permits);
    }

    #[tokio::test]
    async fn sma_crossover_exit_cancels_unfilled_buys_and_only_sells_held_shares() {
        let dir = tempfile::tempdir().unwrap();
        let backend = offline_backend(dir.path());
        let base = 1_767_625_200_000_i64;
        // 10s bars with 60s latency so the buy order is still Working when the crossover reverses down.
        let closes = [100.0, 100.0, 105.0, 110.0, 80.0, 70.0];
        let candles: Vec<BacktestCandle> = closes
            .iter()
            .enumerate()
            .map(|(i, &c)| BacktestCandle {
                datetime: base + i as i64 * 10_000,
                open: c,
                high: c + 0.5,
                low: c - 0.5,
                close: c,
                volume: 10_000,
            })
            .collect();
        let req = BacktestRequest {
            symbols: vec!["AAPL".into()],
            strategy: BacktestStrategy::SmaCrossover {
                fast_period: 1,
                slow_period: 2,
                position_size: Decimal::from(10),
            },
            history: None,
            candles: Some(BTreeMap::from([("AAPL".to_owned(), candles)])),
            starting_cash: Some(Decimal::from(10_000)),
            simulation: Some(BacktestSimulation {
                candle_ms: Some(10_000),
                execution_latency_ms: Some(60_000),
                ..Default::default()
            }),
        };
        let res = run(&backend, req).await.unwrap();
        assert_eq!(res["data"]["rejectedOrders"], 0, "{res}");
        assert_eq!(res["data"]["fills"], 0, "{res}");
    }
}
