//! `get_performance`: an account's round trips and profit and loss, worked
//! out from its own fills, so a model evaluates its trading from verified
//! numbers instead of doing the arithmetic.
//!
//! The orders entered in the window are read through the backend (live
//! Schwab or the paper venue, which renders its fills in Schwab's shape),
//! their executions become [`Fill`]s and [`rustyschwab::performance::analyze`]
//! does the accounting. Only fills in the window's orders are seen:
//! a position opened before the window has no entry to match, and the call
//! says so when the account's holdings disagree with what the fills leave.
//!
//! The SDK needs a starting equity to measure returns against. It is the
//! account's current liquidation value less the window's net profit and
//! loss, which holds only while nothing else moved the balance (deposits,
//! withdrawals, dividends); without an account value the return and ratio
//! fields are null and `warnings` says why.

use std::collections::{BTreeMap, HashMap, HashSet};

use jiff::{SignedDuration, Timestamp};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::{Decimal, RoundingStrategy};
use rustyschwab::performance::{self, Fill, PerformanceOptions, PerformanceReport, Side};
use rustyschwab_types::accounts::Position;
use rustyschwab_types::common::{AssetType, parse_schwab_time};
use rustyschwab_types::market_data::{QuoteField, QuoteItem};
use rustyschwab_types::trading::{
    ExecutionLeg, Order, OrderActivityType, OrderLeg, OrdersParams, TransactionType,
    TransactionsParams,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::backend::Backend;
use crate::contract::ToolFailure;
use crate::portfolio::ORDER_LOOKBACK_DAYS;
use crate::query::{FlexibleTime, window_of};

/// Width of an omitted window, ending at its end.
pub const DEFAULT_WINDOW_DAYS: i64 = 30;

/// The most round trips listed, the most recent by exit time; the rest are
/// counted but not listed, and every statistic covers all of them.
pub const MAX_ROUND_TRIPS: usize = 100;

/// The most open symbols quoted for marks; the rest are valued at their
/// last fill price.
const MAX_MARKED_SYMBOLS: usize = 100;

/// Contracts per equity option unless the operator or Schwab says otherwise.
const OPTION_MULTIPLIER: i64 = 100;

/// Schwab's default page of an order list: a list this long may be cut off.
const ORDER_PAGE: usize = 3000;

/// Open quantity this close to the account's own is the same quantity.
const QUANTITY_TOLERANCE: f64 = 1e-6;

/// The operator-verified contract multipliers by option symbol: a
/// principal's `option_multipliers`.
pub type Multipliers = HashMap<String, Decimal>;

const NOTES: &str = "Covers the fills of orders entered in the window, matched first in first \
     out; a position opened before the window has no entry here, so its closing fills open a \
     position instead (warnings name any symbol whose holdings disagree). Schwab's order data \
     carries no commissions or fees, so live fees are zero and net equals gross (the paper \
     venue reports its own). Unrealized profit \
     and loss values open lots at the quote in `marks` (source quote) or, failing that, the \
     last fill price (source last_fill). The equity curve is built from the fills and the \
     ratios (sharpe, sortino, volatility) use only the days with fills: indicative, not a \
     substitute for a daily account history. Fills of futures, forex and fixed income are \
     skipped (`skippedExecutions`).";

/// `get_performance` arguments, the shape of the tool's signature, so the
/// authorized transport extracts them from raw arguments exactly as the
/// `#[tool]` macro does.
#[derive(Debug, Deserialize)]
pub struct Request {
    pub account_hash: String,
    #[serde(default)]
    pub since: Option<FlexibleTime>,
    #[serde(default)]
    pub until: Option<FlexibleTime>,
    #[serde(default)]
    pub symbols: Option<Vec<String>>,
    #[serde(default)]
    pub include_fees: bool,
}

impl Request {
    pub fn parse(args: Value) -> Result<Self, ToolFailure> {
        serde_json::from_value(args).map_err(|e| {
            ToolFailure::invalid_arguments(format!("Invalid get_performance arguments: {e}"))
        })
    }
}

/// The span of orders read: where the request put it and whether Schwab's
/// list horizon cut it short.
#[derive(Debug, PartialEq)]
struct Window {
    since: Timestamp,
    until: Timestamp,
    clamped: bool,
}

impl Window {
    /// The request's window, by default the last [`DEFAULT_WINDOW_DAYS`]
    /// ending `now`. With `horizon`, a start older than Schwab's order list
    /// reaches is moved up to it.
    fn resolve(request: &Request, now: Timestamp, horizon: bool) -> Result<Self, ToolFailure> {
        let (mut since, until) = window_of(
            request.since.as_ref(),
            request.until.as_ref(),
            now,
            DEFAULT_WINDOW_DAYS,
        )
        .map_err(ToolFailure::invalid_arguments)?;
        let mut clamped = false;
        let oldest = now - SignedDuration::from_hours(ORDER_LOOKBACK_DAYS * 24);
        if horizon && since < oldest {
            since = oldest;
            clamped = true;
        }
        if since > until {
            return Err(ToolFailure::invalid_arguments(if clamped {
                format!(
                    "The window ends before the {ORDER_LOOKBACK_DAYS} days of orders Schwab \
                     lists; `until` must be later than {}",
                    oldest.strftime("%Y-%m-%dT%H:%M:%SZ")
                )
            } else {
                "`since` must not be after `until`".to_owned()
            }));
        }
        Ok(Self {
            since,
            until,
            clamped,
        })
    }
}

/// The symbols a request narrows to, upper-cased; an option matches by its
/// own symbol or its underlying's.
struct SymbolFilter(Option<HashSet<String>>);

impl SymbolFilter {
    fn new(symbols: Option<&[String]>) -> Self {
        Self(symbols.filter(|s| !s.is_empty()).map(|symbols| {
            symbols
                .iter()
                .map(|s| s.trim().to_ascii_uppercase())
                .collect()
        }))
    }

    fn allows(&self, leg: &OrderLeg) -> bool {
        let Some(wanted) = &self.0 else {
            return true;
        };
        let instrument = &leg.instrument;
        wanted.contains(&instrument.symbol.trim().to_ascii_uppercase())
            || instrument
                .underlying_symbol
                .as_deref()
                .is_some_and(|u| wanted.contains(&u.trim().to_ascii_uppercase()))
    }

    fn names(&self) -> Option<Vec<&str>> {
        self.0.as_ref().map(|set| {
            let mut names: Vec<&str> = set.iter().map(String::as_str).collect();
            names.sort_unstable();
            names
        })
    }
}

/// The fills found in a set of orders.
#[derive(Debug, Default, PartialEq)]
struct Extraction {
    /// In time order; fills with the same time keep their orders' id order.
    fills: Vec<Fill>,
    /// Orders that contributed at least one fill.
    orders_with_fills: usize,
    /// Executions that could not become a fill: no price, quantity, time or
    /// leg, an instruction that is neither a buy nor a sell, or an asset
    /// this tool does not value.
    skipped: usize,
    /// Everything each order executed, by order id, whether or not its
    /// executions became fills: what a fee Schwab charges the whole order
    /// is apportioned against.
    executed: HashMap<String, Volume>,
}

/// How much an order, or the part of it that became fills, executed.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Volume {
    quantity: Decimal,
    /// Quantity times price times multiplier (1 for an asset this tool
    /// does not value).
    notional: Decimal,
    /// An execution had a quantity but no price, so `notional` is partial.
    unpriced: bool,
}

impl Volume {
    fn add(&mut self, quantity: Decimal, price: Option<Decimal>, multiplier: Decimal) {
        self.quantity = match self.quantity.checked_add(quantity) {
            Some(total) => total,
            None => {
                self.unpriced = true;
                return;
            }
        };
        match price {
            Some(price) => {
                match quantity
                    .checked_mul(price)
                    .and_then(|v| v.checked_mul(multiplier))
                    .and_then(|v| self.notional.checked_add(v))
                {
                    Some(total) => self.notional = total,
                    None => self.unpriced = true,
                }
            }
            None => self.unpriced = true,
        }
    }

    /// The share of `whole` that `self` is: by notional when both are fully
    /// priced, else by quantity; `None` when `whole` executed nothing.
    fn share_of(&self, whole: &Volume) -> Option<Decimal> {
        if !self.unpriced && !whole.unpriced && whole.notional > Decimal::ZERO {
            self.notional.checked_div(whole.notional)
        } else if whole.quantity > Decimal::ZERO {
            self.quantity.checked_div(whole.quantity)
        } else {
            None
        }
    }
}

/// `order` and its children, each order once: Schwab lists the legs of a
/// trigger, bracket or one-cancels-other order nested under their parent.
fn flatten<'a>(order: &'a Order, seen: &mut HashSet<&'a str>, out: &mut Vec<&'a Order>) {
    if order.order_id.as_deref().is_some_and(|id| !seen.insert(id)) {
        return;
    }
    out.push(order);
    for child in &order.child_order_strategies {
        flatten(child, seen, out);
    }
}

/// The leg an execution leg belongs to: the one with its `legId`; Schwab
/// numbers legs from 1 in collection order, so a collection without ids is
/// read that way; and a single-leg order has only one leg to give.
fn resolve_leg(order: &Order, leg_id: Option<i64>) -> Option<&OrderLeg> {
    let legs = &order.order_leg_collection;
    if let Some(id) = leg_id {
        if let Some(leg) = legs.iter().find(|leg| leg.leg_id == Some(id)) {
            return Some(leg);
        }
        if legs.iter().all(|leg| leg.leg_id.is_none()) {
            return id
                .checked_sub(1)
                .and_then(|i| usize::try_from(i).ok())
                .and_then(|i| legs.get(i));
        }
    }
    match legs.as_slice() {
        [only] => Some(only),
        _ => None,
    }
}

/// Currency per price point per contract: shares and fund units are 1, an
/// option's the operator's verified multiplier, else Schwab's own, else 100.
/// `None` for an asset whose price is not per unit (futures, forex, bonds).
fn multiplier(leg: &OrderLeg, multipliers: &Multipliers) -> Option<Decimal> {
    match leg.instrument.asset_type {
        AssetType::Equity
        | AssetType::MutualFund
        | AssetType::CashEquivalent
        | AssetType::CollectiveInvestment => Some(Decimal::ONE),
        AssetType::Option => Some(
            multipliers
                .get(&leg.instrument.symbol)
                .copied()
                .filter(|m| *m > Decimal::ZERO)
                .or_else(|| {
                    leg.instrument
                        .option_multiplier
                        .filter(|m| *m > 0)
                        .map(Decimal::from)
                })
                .unwrap_or_else(|| Decimal::from(OPTION_MULTIPLIER)),
        ),
        _ => None,
    }
}

/// A Schwab number as a decimal, to the six places a price or share count
/// is quoted in.
fn decimal(value: f64) -> Option<Decimal> {
    Decimal::from_f64(value).map(|d| d.round_dp(6).normalize())
}

/// The fee on an execution leg: Schwab's order data carries none, but the
/// paper venue puts its fee there as `fee`. Absent or negative, zero.
fn fee_of(execution: &ExecutionLeg) -> Decimal {
    execution
        .extra
        .get("fee")
        .and_then(Value::as_f64)
        .filter(|fee| *fee >= 0.0)
        .and_then(decimal)
        .unwrap_or(Decimal::ZERO)
}

/// The fills of every execution in `orders` (children included) that the
/// filter allows. An execution counts when its activity is an `EXECUTION`
/// whose `executionType` is `FILL` or absent: `CANCELED` has been observed
/// there, with a zero price.
fn extract(orders: &[Order], multipliers: &Multipliers, filter: &SymbolFilter) -> Extraction {
    let mut seen = HashSet::new();
    let mut flat = Vec::new();
    for order in orders {
        flatten(order, &mut seen, &mut flat);
    }
    // (time, order id, position among the order's fills) fixes the order of
    // fills that share a second, which is all the time Schwab reports.
    let mut keyed: Vec<((i64, u64, usize), Fill)> = Vec::new();
    let mut extraction = Extraction::default();
    for order in flat {
        let entered = order
            .entered_time
            .as_deref()
            .and_then(|t| parse_schwab_time(t).ok());
        let order_key = order
            .order_id
            .as_deref()
            .and_then(|id| id.parse::<u64>().ok())
            .unwrap_or(u64::MAX);
        let before = keyed.len();
        let executions = order
            .order_activity_collection
            .iter()
            .filter(|activity| {
                activity.activity_type == Some(OrderActivityType::Execution)
                    && activity
                        .execution_type
                        .as_deref()
                        .is_none_or(|kind| kind.eq_ignore_ascii_case("FILL"))
            })
            .flat_map(|activity| &activity.execution_legs);
        for execution in executions {
            let leg = resolve_leg(order, execution.leg_id);
            if let (Some(id), Some(quantity)) = (
                order.order_id.as_ref(),
                execution
                    .quantity
                    .and_then(decimal)
                    .filter(|q| *q > Decimal::ZERO),
            ) {
                extraction.executed.entry(id.clone()).or_default().add(
                    quantity,
                    execution
                        .price
                        .and_then(decimal)
                        .filter(|p| *p > Decimal::ZERO),
                    leg.and_then(|leg| multiplier(leg, multipliers))
                        .unwrap_or(Decimal::ONE),
                );
            }
            let Some(leg) = leg else {
                extraction.skipped += 1;
                continue;
            };
            if !filter.allows(leg) {
                continue;
            }
            let at = execution
                .time
                .as_deref()
                .and_then(|t| parse_schwab_time(t).ok())
                .or(entered);
            let fill = (|| {
                Some(Fill {
                    symbol: leg.instrument.symbol.clone(),
                    side: if leg.instruction.buys()? {
                        Side::Buy
                    } else {
                        Side::Sell
                    },
                    quantity: decimal(execution.quantity?).filter(|q| *q > Decimal::ZERO)?,
                    price: decimal(execution.price?).filter(|p| *p > Decimal::ZERO)?,
                    fee: fee_of(execution),
                    at_ms: at?.as_millisecond(),
                    multiplier: multiplier(leg, multipliers)?,
                    order_id: order.order_id.clone(),
                    event_sequence: None,
                })
            })();
            match fill {
                Some(fill) => keyed.push(((fill.at_ms, order_key, keyed.len()), fill)),
                None => extraction.skipped += 1,
            }
        }
        if keyed.len() > before {
            extraction.orders_with_fills += 1;
        }
    }
    keyed.sort_by_key(|(key, _)| *key);
    extraction.fills = keyed.into_iter().map(|(_, fill)| fill).collect();
    extraction
}

/// Where a symbol's open lots were valued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkSource {
    Quote,
    LastFill,
}

impl MarkSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Quote => "quote",
            Self::LastFill => "last_fill",
        }
    }
}

/// The price a quote values a position at: the mark, else the midpoint of a
/// two-sided market, else the last trade. A paper quote the venue calls
/// stale (`fresh: false`) is no price.
fn mark_of(item: &QuoteItem) -> Option<Decimal> {
    if item.extra.get("fresh") == Some(&Value::Bool(false)) {
        return None;
    }
    let quote = item.quote.as_ref()?;
    let positive = |price: Option<f64>| price.filter(|p| *p > 0.0);
    let midpoint = match (positive(quote.bid_price), positive(quote.ask_price)) {
        (Some(bid), Some(ask)) => Some((bid + ask) / 2.0),
        _ => None,
    };
    positive(quote.mark)
        .or(midpoint)
        .or_else(|| positive(quote.last_price))
        .and_then(decimal)
}

/// Quotes for the open `symbols`; those the venue would not quote are
/// absent, and a failed read is a warning.
async fn marks(
    backend: &Backend,
    symbols: &[String],
    warnings: &mut Vec<String>,
) -> BTreeMap<String, Decimal> {
    let mut marks = BTreeMap::new();
    if symbols.is_empty() {
        return marks;
    }
    let quoted = &symbols[..symbols.len().min(MAX_MARKED_SYMBOLS)];
    if quoted.len() < symbols.len() {
        warnings.push(format!(
            "Only the first {MAX_MARKED_SYMBOLS} open symbols were quoted; the rest are valued \
             at their last fill price"
        ));
    }
    let refs: Vec<&str> = quoted.iter().map(String::as_str).collect();
    match backend.quotes(&refs, &[QuoteField::Quote], None).await {
        Ok(response) => {
            for symbol in quoted {
                if let Some(mark) = response.quotes.get(symbol).and_then(mark_of) {
                    marks.insert(symbol.clone(), mark);
                }
            }
        }
        Err(failure) => warnings.push(format!(
            "Open positions were not marked to market ({}); they are valued at their last fill \
             price",
            failure.message
        )),
    }
    marks
}

/// Net signed quantity by symbol across the account's positions.
fn held(positions: &[Position]) -> BTreeMap<String, f64> {
    let mut held: BTreeMap<String, f64> = BTreeMap::new();
    for position in positions {
        if let Some(instrument) = &position.instrument {
            *held.entry(instrument.symbol.clone()).or_default() +=
                position.long_quantity.unwrap_or(0.0) - position.short_quantity.unwrap_or(0.0);
        }
    }
    held
}

/// One warning for each symbol the window's fills leave open in a quantity
/// the account does not hold: the position, or part of it, predates the
/// window or moved without an order (an expiration, an assignment).
fn reconcile(report: &PerformanceReport, held: &BTreeMap<String, f64>) -> Vec<String> {
    report
        .symbols
        .iter()
        .filter_map(|(symbol, stats)| {
            let from_fills = stats.open_quantity.to_f64()?;
            let account = held.get(symbol).copied().unwrap_or(0.0);
            ((account - from_fills).abs() > QUANTITY_TOLERANCE).then(|| {
                format!(
                    "{symbol}: the account holds {account} but the window's fills leave \
                     {from_fills}; the position, or part of it, predates the window or moved \
                     without an order, so its profit and loss here is incomplete"
                )
            })
        })
        .collect()
}

fn analyze(
    fills: &[Fill],
    marks: &BTreeMap<String, Decimal>,
    starting_equity: Decimal,
) -> Result<PerformanceReport, ToolFailure> {
    let mut options = PerformanceOptions::new(starting_equity);
    options.marks = marks.clone();
    performance::analyze(fills, &[], &options)
        .map_err(|e| ToolFailure::internal("Performance analysis failed", e))
}

/// `snake_case` to `camelCase`, the casing of every other tool's payload.
fn camel_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    let mut upper = false;
    for c in key.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// `value` with its object keys camel-cased, except the keys of any
/// `symbols` object, which are instrument symbols.
fn camel_case(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let value = match (key.as_str(), value) {
                        ("symbols", Value::Object(by_symbol)) => Value::Object(
                            by_symbol
                                .into_iter()
                                .map(|(symbol, report)| (symbol, camel_case(report)))
                                .collect(),
                        ),
                        (_, value) => camel_case(value),
                    };
                    (camel_key(&key), value)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(camel_case).collect()),
        other => other,
    }
}

/// Fields measured against the starting equity.
const EQUITY_FIELDS: &[&str] = &[
    "start_equity",
    "end_equity",
    "net_return",
    "max_drawdown",
    "annualized_return",
    "volatility",
    "sharpe",
    "sortino",
    "calmar",
];

/// The report as the tool returns it: the SDK's figures, camel-cased, with
/// the daily series and the benchmark (nothing to compare against) left out
/// and the round trips cut to the most recent [`MAX_ROUND_TRIPS`].
pub(crate) fn report_payload(
    report: &PerformanceReport,
    equity_known: bool,
    keep_benchmark: bool,
) -> Result<Map<String, Value>, ToolFailure> {
    let Value::Object(mut report_json) = serde_json::to_value(report)
        .map_err(|e| ToolFailure::internal("Performance report serialization", e))?
    else {
        unreachable!("the report serializes as an object")
    };
    report_json.remove("daily");
    if !keep_benchmark {
        report_json.remove("benchmark_return");
        report_json.remove("excess_return");
    }
    if !equity_known {
        for field in EQUITY_FIELDS {
            report_json.insert((*field).to_owned(), Value::Null);
        }
    }
    let total = report.round_trips.len();
    let listed = &report.round_trips[total.saturating_sub(MAX_ROUND_TRIPS)..];
    report_json.insert(
        "round_trips".into(),
        serde_json::to_value(listed)
            .map_err(|e| ToolFailure::internal("Round trip serialization", e))?,
    );
    let Value::Object(mut out) = camel_case(Value::Object(report_json)) else {
        unreachable!("camel_case keeps an object an object")
    };
    out.insert("roundTripsTotal".into(), total.into());
    out.insert("roundTripsOmitted".into(), (total - listed.len()).into());
    Ok(out)
}

#[cfg(test)]
fn payload(
    report: &PerformanceReport,
    equity_known: bool,
) -> Result<Map<String, Value>, ToolFailure> {
    report_payload(report, equity_known, false)
}

/// The net fee on a transaction: its fee items' costs with the sign turned
/// so a charge (negative cost) is positive and a credit (positive cost)
/// reduces it.
pub(crate) fn transaction_fee(tx: &rustyschwab_types::trading::Transaction) -> Option<Decimal> {
    let mut any = false;
    let fee = tx
        .transfer_items
        .iter()
        .filter(|item| item.fee_type.is_some())
        .filter_map(|item| item.cost.filter(|c| c.is_finite()).and_then(decimal))
        .fold(Decimal::ZERO, |acc, cost| {
            any = true;
            acc - cost
        });
    any.then_some(fee)
}

/// Add Schwab's transaction fees to the live fills of `extraction`.
///
/// Transactions are read from the window's start to the later of its end
/// and the last fill (orders entered in the window can fill after it). An
/// order's fee is charged in the share of the order that became fills
/// here (by notional, or by quantity when an execution has no price), so a
/// symbols filter or an unvalued leg does not load the whole fee onto the
/// rest; that share is spread over the order's fills by notional. An order
/// whose fee items net to a credit adds no fee and is named in `warnings`.
async fn apply_live_fees(
    backend: &Backend,
    account_hash: &str,
    window: &Window,
    now: Timestamp,
    extraction: &mut Extraction,
    warnings: &mut Vec<String>,
) -> bool {
    let fills = &mut extraction.fills;
    if !matches!(backend, Backend::Live(_)) || fills.is_empty() {
        return false;
    }
    let last_fill = fills
        .iter()
        .map(|fill| fill.at_ms)
        .max()
        .and_then(|ms| Timestamp::from_millisecond(ms).ok());
    // A minute of slack for a transaction stamped just after its execution.
    let end_date = last_fill
        .map(|at| (at + SignedDuration::from_secs(60)).min(now.max(window.until)))
        .map_or(window.until, |at| at.max(window.until));
    let params = TransactionsParams {
        start_date: window.since,
        end_date,
        types: vec![TransactionType::Trade],
        symbol: None,
    };
    let txs = match backend.transactions(account_hash, &params).await {
        Ok(txs) => txs,
        Err(failure) => {
            warnings.push(format!(
                "Live transaction fees were not read ({}); fees remain zero",
                failure.message
            ));
            return false;
        }
    };
    let mut fees_by_order: BTreeMap<String, Decimal> = BTreeMap::new();
    for tx in &txs {
        let Some(order_id) = tx.order_id.as_ref().filter(|id| !id.is_empty()) else {
            continue;
        };
        if let Some(fee) = transaction_fee(tx) {
            *fees_by_order
                .entry(order_id.clone())
                .or_insert(Decimal::ZERO) += fee;
        }
    }
    let mut indices_by_order: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, fill) in fills.iter().enumerate() {
        if let Some(order_id) = &fill.order_id {
            indices_by_order
                .entry(order_id.clone())
                .or_default()
                .push(idx);
        }
    }
    let mut credited = Vec::new();
    for (order_id, order_fee) in fees_by_order {
        let Some(indices) = indices_by_order.get(&order_id) else {
            continue;
        };
        if order_fee < Decimal::ZERO {
            credited.push(order_id);
            continue;
        }
        let mut overflowed = false;
        let mut notionals: Vec<Decimal> = Vec::with_capacity(indices.len());
        let mut total_notional = Decimal::ZERO;
        for &i in indices {
            let Some(n) = fills[i]
                .quantity
                .checked_mul(fills[i].price)
                .and_then(|v| v.checked_mul(fills[i].multiplier))
                .map(|v| v.abs())
            else {
                overflowed = true;
                break;
            };
            let Some(sum) = total_notional.checked_add(n) else {
                overflowed = true;
                break;
            };
            total_notional = sum;
            notionals.push(n);
        }
        let mut kept = Volume::default();
        for &i in indices {
            kept.add(fills[i].quantity, Some(fills[i].price), fills[i].multiplier);
        }
        let share = extraction
            .executed
            .get(&order_id)
            .and_then(|whole| kept.share_of(whole))
            .map_or(Decimal::ONE, |share| share.min(Decimal::ONE));
        let Some(total_fee) = order_fee.checked_mul(share).map(|v| v.round_dp(6)) else {
            warnings.push(format!(
                "Fee allocation overflowed for order {order_id}; fee skipped"
            ));
            continue;
        };
        if overflowed {
            warnings.push(format!(
                "Fee notional overflowed for order {order_id}; fee skipped"
            ));
            continue;
        }
        if let Some((first, rest)) = indices.split_first() {
            let mut allocated = Decimal::ZERO;
            let mut parts = Vec::with_capacity(rest.len());
            let mut div_overflow = false;
            for pos in 0..rest.len() {
                let part = if total_notional > Decimal::ZERO {
                    total_fee
                        .checked_mul(notionals[pos + 1])
                        .and_then(|v| v.checked_div(total_notional))
                } else {
                    total_fee.checked_div(Decimal::from(indices.len()))
                };
                let Some(part) =
                    part.map(|p| p.round_dp_with_strategy(6, RoundingStrategy::ToZero))
                else {
                    div_overflow = true;
                    break;
                };
                let Some(next_allocated) = allocated.checked_add(part) else {
                    div_overflow = true;
                    break;
                };
                allocated = next_allocated;
                parts.push(part);
            }
            if div_overflow {
                warnings.push(format!(
                    "Fee allocation arithmetic overflowed for order {order_id}; fee skipped"
                ));
                continue;
            }
            let Some(remainder) = total_fee.checked_sub(allocated) else {
                warnings.push(format!(
                    "Fee remainder overflowed for order {order_id}; fee skipped"
                ));
                continue;
            };
            let Some(first_fee) = fills[*first].fee.checked_add(remainder) else {
                warnings.push(format!(
                    "Fee accumulation overflowed for order {order_id}; fee skipped"
                ));
                continue;
            };
            let mut updated_rest = Vec::with_capacity(rest.len());
            let mut add_overflow = false;
            for (&idx, part) in rest.iter().zip(parts.iter().copied()) {
                match fills[idx].fee.checked_add(part) {
                    Some(v) => updated_rest.push((idx, v)),
                    None => {
                        add_overflow = true;
                        break;
                    }
                }
            }
            if add_overflow {
                warnings.push(format!(
                    "Fee accumulation overflowed for order {order_id}; fee skipped"
                ));
                continue;
            }
            for (idx, fee) in updated_rest {
                fills[idx].fee = fee;
            }
            fills[*first].fee = first_fee;
        }
    }
    if !credited.is_empty() {
        warnings.push(format!(
            "The fee items of order(s) {} net to a credit; no fee is added for them",
            credited.join(", ")
        ));
    }
    true
}

/// The tool's answer, enveloped with the backend's provenance.
///
/// `multipliers` are the principal's verified option multipliers; the
/// unauthorized transport has none.
pub async fn collect(
    backend: &Backend,
    request: Request,
    multipliers: &Multipliers,
) -> Result<Value, ToolFailure> {
    let now = backend.now().await?;
    // The paper venue keeps every order, so only Schwab's list has a horizon.
    let window = Window::resolve(&request, now, matches!(backend, Backend::Live(_)))?;
    let params = OrdersParams::new(window.since, window.until);
    params.validate()?;
    let orders = backend
        .account_orders(&request.account_hash, &params)
        .await?;

    let filter = SymbolFilter::new(request.symbols.as_deref());
    let mut extraction = extract(&orders, multipliers, &filter);
    let mut warnings = Vec::new();
    if orders.len() >= ORDER_PAGE {
        warnings.push(format!(
            "Schwab returned {} orders, its page size: older orders in the window may be missing; \
             narrow `since`",
            orders.len()
        ));
    }
    let fees_included = if request.include_fees {
        apply_live_fees(
            backend,
            &request.account_hash,
            &window,
            now,
            &mut extraction,
            &mut warnings,
        )
        .await
    } else {
        false
    };

    // The account is read for what the report is measured against and
    // checked with; the orders alone still answer without it.
    let account = match backend.account(&request.account_hash, true).await {
        Ok(account) => Some(account.securities_account),
        Err(failure) => {
            warnings.push(format!("The account was not read: {}", failure.message));
            None
        }
    };

    // A first pass finds what is open, a second values it at quotes, and
    // the third measures it against the equity the window started from.
    let unmarked = analyze(&extraction.fills, &BTreeMap::new(), Decimal::ONE)?;
    let open: Vec<String> = unmarked
        .symbols
        .iter()
        .filter(|(_, stats)| !stats.open_quantity.is_zero())
        .map(|(symbol, _)| symbol.clone())
        .collect();
    let quotes = marks(backend, &open, &mut warnings).await;
    let marked = analyze(&extraction.fills, &quotes, Decimal::ONE)?;

    let liquidation = account
        .as_ref()
        .and_then(|a| a.current_balances.as_ref())
        .and_then(|b| b.liquidation_value)
        .and_then(decimal);
    let starting = liquidation
        .and_then(|value| value.checked_sub(marked.net_pnl))
        .filter(|start| *start > Decimal::ZERO);
    if starting.is_none() {
        warnings.push(
            "No starting equity could be derived (the account's liquidation value was missing \
             or less than the window's profit): returns, drawdown fraction and ratios are null"
                .to_owned(),
        );
    }
    let report = match starting {
        Some(start) => analyze(&extraction.fills, &quotes, start)?,
        None => marked,
    };

    if let Some(account) = &account {
        warnings.extend(reconcile(
            &report,
            &held(account.positions.as_deref().unwrap_or_default()),
        ));
    }

    let mark_sources: Map<String, Value> = report
        .symbols
        .iter()
        .filter(|(_, stats)| stats.mark.is_some())
        .map(|(symbol, stats)| {
            let source = if quotes.contains_key(symbol) {
                MarkSource::Quote
            } else {
                MarkSource::LastFill
            };
            (
                symbol.clone(),
                json!({"price": stats.mark, "source": source.as_str()}),
            )
        })
        .collect();

    let mut out = report_payload(&report, starting.is_some(), false)?;
    out.insert("feesIncluded".into(), fees_included.into());
    out.insert(
        "window".into(),
        json!({
            "since": rustyschwab_types::common::schwab_timestamp(window.since),
            "until": rustyschwab_types::common::schwab_timestamp(window.until),
            "clampedToOrderHorizon": window.clamped,
        }),
    );
    out.insert("symbolsFilter".into(), json!(filter.names()));
    out.insert("ordersRead".into(), orders.len().into());
    out.insert(
        "ordersWithFills".into(),
        extraction.orders_with_fills.into(),
    );
    out.insert("fills".into(), extraction.fills.len().into());
    out.insert("skippedExecutions".into(), extraction.skipped.into());
    out.insert("marks".into(), Value::Object(mark_sources));
    out.insert("warnings".into(), json!(warnings));
    out.insert("notes".into(), NOTES.into());
    crate::contract::envelope(backend.source(), Value::Object(out))
}

#[cfg(test)]
mod tests;
