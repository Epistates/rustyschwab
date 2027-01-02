//! A principal's trading guardrails beyond its per-order caps: which
//! symbols it may trade, how far through the market it may price a limit
//! order, and how much it may submit in a trading day.
//!
//! - **Symbols.** `allowed_symbols` (empty: any) and `denied_symbols` name
//!   equities, and options by their underlying or their own OSI symbol.
//!   Every leg of every order in the strategy is judged; a denial wins.
//! - **Price collar.** `price_collar_bps` refuses a limit order (`LIMIT`,
//!   `LIMIT_ON_CLOSE`, or `STOP_LIMIT`) priced more than that many basis
//!   points through the far side of the market: a buy above the ask, or a
//!   sell below the bid, by more than the collar. For a sell `STOP_LIMIT`,
//!   both `price` and `stop_price` are checked against the bid; for a buy
//!   `STOP_LIMIT`, `price` is checked against the ask. A passive price is
//!   never refused. The quote is read when the order is judged; with no
//!   two-sided market the mark, then the last trade, stands in, and with
//!   neither the order is refused. A principal that can trade must set one:
//!   the notional caps and the daily budget value an order at its limit,
//!   and a sell's limit is only a floor, so it is the collar that keeps a
//!   sell's counted notional near what it fills for.
//! - **Daily budget.** `max_daily_orders` and `max_daily_notional` bound the
//!   submissions (`place_order` and `replace_order`) a principal starts in
//!   a New York trading day, by the audit journal's clock (the client's),
//!   with each order's bounded
//!   notional as the policy computes it. A submission that produced no
//!   order (refused here or by the venue) does not count. The budget is judged after the
//!   submission's audit record opens: a principal has one submission in
//!   flight at a time, so two cannot both take the last of the budget.
use crate::contract::{FailureCode, ToolFailure};
use crate::journal::Dispatch;
use crate::policy::{self, PrincipalPolicy};
use rust_decimal::Decimal;
use rustyschwab::broker::TradingBackend;
use rustyschwab::execution::{OrderJournal, SubmissionOutcome, SubmissionRecord};
use rustyschwab::{Error, Result};
use rustyschwab_types::common::AssetType;
use rustyschwab_types::trading::{OptionSymbol, OrderRequest, OrderRequestLeg, OrderType};
use serde::Serialize;
use serde_json::Value;

/// Every leg of `order` and of its child strategies.
fn legs(order: &OrderRequest) -> Vec<&OrderRequestLeg> {
    let mut legs: Vec<&OrderRequestLeg> = order.order_leg_collection.iter().collect();
    for child in &order.child_order_strategies {
        legs.extend(self::legs(child));
    }
    legs
}

/// The names a symbol list entry may give `leg` by: its own symbol, and an
/// option's underlying.
fn names(leg: &OrderRequestLeg) -> (&str, Option<String>) {
    let symbol = leg.instrument.symbol.as_str();
    let underlying = (leg.instrument.asset_type == AssetType::Option)
        .then(|| symbol.parse::<OptionSymbol>().ok())
        .flatten()
        .map(|option| option.underlying().to_owned());
    (symbol, underlying)
}

/// The first leg of `order` the principal's symbol lists refuse.
pub(crate) fn symbol_denial(policy: &PrincipalPolicy, order: &OrderRequest) -> Option<ToolFailure> {
    legs(order).into_iter().find_map(|leg| {
        let (symbol, underlying) = names(leg);
        let listed = |list: &std::collections::HashSet<String>| {
            list.contains(symbol) || underlying.as_ref().is_some_and(|u| list.contains(u))
        };
        if listed(&policy.denied_symbols) {
            Some(ToolFailure::not_permitted(format!(
                "{symbol} is on this principal's denied symbols"
            )))
        } else if !policy.allowed_symbols.is_empty() && !listed(&policy.allowed_symbols) {
            Some(ToolFailure::not_permitted(format!(
                "{symbol} is not among this principal's allowed symbols"
            )))
        } else {
            None
        }
    })
}

/// Validate a symbol list: upper-case symbols without surrounding space.
pub(crate) fn validate_symbols(
    what: &str,
    symbols: &std::collections::HashSet<String>,
) -> anyhow::Result<()> {
    for symbol in symbols {
        anyhow::ensure!(
            !symbol.is_empty() && symbol.trim() == symbol && symbol.to_ascii_uppercase() == *symbol,
            "{what} entries must be upper-case symbols, got {symbol:?}"
        );
    }
    Ok(())
}

/// The principal's price collar on the order in `args`, when it sets one
/// and the order is valid (an invalid one is refused for that). A refusal
/// is [`Error::RiskDenied`]; a venue that cannot quote fails as it does.
pub(crate) async fn check_collar(
    policy: &PrincipalPolicy,
    venue: &dyn TradingBackend,
    args: &Value,
    now_ms: i64,
) -> Result<()> {
    let Some(bps) = policy.price_collar_bps else {
        return Ok(());
    };
    match policy::order_request(args) {
        Ok(order) => collar(venue, &order, bps.get(), now_ms).await,
        Err(_) => Ok(()),
    }
}

/// Refuse a live quote older than this when judging the price collar.
/// Paper venues already filter stale quotes inside `PaperBroker::touch`
/// against their own (possibly replayed) clock.
const MAX_LIVE_COLLAR_QUOTE_AGE_MS: i64 = 60_000;

async fn checked_touch(
    venue: &dyn TradingBackend,
    symbol: &str,
    buys: bool,
    now_ms: i64,
) -> Result<Decimal> {
    let touch = venue.touch(symbol).await.inspect_err(|e| {
        tracing::warn!(%symbol, error = %e, "the price collar could not read a quote");
    })?;
    let Some(touch) = touch else {
        return Err(Error::RiskDenied(format!(
            "The price collar has no market for {symbol} to judge the price against"
        )));
    };
    if venue.mode() == "live" {
        let Some(quote_time_ms) = touch.quote_time_ms else {
            return Err(Error::RiskDenied(format!(
                "The price collar refused a quote for {symbol} with no timestamp"
            )));
        };
        let age_ms = now_ms.saturating_sub(quote_time_ms);
        if age_ms > MAX_LIVE_COLLAR_QUOTE_AGE_MS {
            return Err(Error::RiskDenied(format!(
                "The price collar refused a stale quote for {symbol} \
                 (age {age_ms} ms > {MAX_LIVE_COLLAR_QUOTE_AGE_MS} ms)"
            )));
        }
    }
    touch.reference(buys).ok_or_else(|| {
        Error::RiskDenied(format!(
            "The price collar has no market for {symbol} to judge the price against"
        ))
    })
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn spread_units(order: &OrderRequest) -> Result<Decimal> {
    use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
    let mut g: u128 = 0;
    for leg in &order.order_leg_collection {
        if leg.quantity <= Decimal::ZERO || !leg.quantity.fract().is_zero() {
            return Err(Error::RiskDenied(
                "The price collar requires positive whole leg quantities for net-priced orders"
                    .into(),
            ));
        }
        let q = leg.quantity.trunc().to_u128().ok_or_else(|| {
            Error::RiskDenied("The price collar overflowed computing spread units".into())
        })?;
        g = if g == 0 { q } else { gcd_u128(g, q) };
    }
    if g == 0 {
        return Err(Error::RiskDenied(
            "The price collar found no legs for net-priced order".into(),
        ));
    }
    Decimal::from_u128(g).ok_or_else(|| {
        Error::RiskDenied("The price collar overflowed computing spread units".into())
    })
}

/// Refuse a limit or net-priced order in `order` priced more than `bps` basis
/// points through the far side of the market, reading the quotes from `venue`.
async fn collar(
    venue: &dyn TradingBackend,
    order: &OrderRequest,
    bps: u32,
    now_ms: i64,
) -> Result<()> {
    // Basis points: ten thousandths.
    let band = Decimal::new(i64::from(bps), 4);
    for node in limit_orders(order) {
        if matches!(
            node.order_type,
            Some(OrderType::NetDebit | OrderType::NetCredit)
        ) {
            let Some(price) = node.price else {
                continue;
            };
            if node.order_leg_collection.is_empty() {
                return Err(Error::RiskDenied(
                    "The price collar found no legs for net-priced order".into(),
                ));
            }
            let units = spread_units(node)?;
            let is_debit = node.order_type == Some(OrderType::NetDebit);
            let mut net_ref = Decimal::ZERO;
            for leg in &node.order_leg_collection {
                let Some(buys) = leg.instruction.buys() else {
                    return Err(Error::RiskDenied(
                        "The price collar cannot price a leg without a buy/sell instruction".into(),
                    ));
                };
                let symbol = leg.instrument.symbol.as_str();
                let leg_ref = checked_touch(venue, symbol, buys, now_ms).await?;
                let ratio = leg.quantity.checked_div(units).ok_or_else(|| {
                    Error::RiskDenied("The price collar overflowed computing leg ratio".into())
                })?;
                let leg_contrib = ratio.checked_mul(leg_ref).ok_or_else(|| {
                    Error::RiskDenied("The price collar overflowed computing net quote".into())
                })?;
                net_ref = if is_debit == buys {
                    net_ref.checked_add(leg_contrib)
                } else {
                    net_ref.checked_sub(leg_contrib)
                }
                .ok_or_else(|| {
                    Error::RiskDenied("The price collar overflowed computing net quote".into())
                })?;
            }
            let through = if is_debit {
                let bound = if net_ref > Decimal::ZERO {
                    net_ref.checked_mul(Decimal::ONE + band).ok_or_else(|| {
                        Error::RiskDenied("The price collar overflowed computing bound".into())
                    })?
                } else {
                    net_ref
                };
                (price > bound).then_some((bound, "at most", "NET_DEBIT"))
            } else {
                let bound = if net_ref > Decimal::ZERO {
                    net_ref.checked_mul(Decimal::ONE - band).ok_or_else(|| {
                        Error::RiskDenied("The price collar overflowed computing bound".into())
                    })?
                } else {
                    net_ref
                };
                (price < bound).then_some((bound, "at least", "NET_CREDIT"))
            };
            if let Some((bound, limit, kind)) = through {
                return Err(Error::RiskDenied(format!(
                    "{kind} limit {price} is more than {bps} bps through the synthetic market \
                     ({net_ref}); the collar allows {limit} {bound}",
                    net_ref = net_ref.round_dp(4).normalize(),
                    bound = bound.round_dp(4).normalize(),
                )));
            }
            continue;
        }
        let [leg] = node.order_leg_collection.as_slice() else {
            return Err(Error::RiskDenied(
                "The price collar judges single-leg limit orders only".into(),
            ));
        };
        let (Some(price), Some(buys)) = (node.price, leg.instruction.buys()) else {
            continue;
        };
        let symbol = leg.instrument.symbol.as_str();
        let reference = checked_touch(venue, symbol, buys, now_ms).await?;
        let (bound, is_sell_stop_limit) = if buys {
            (reference * (Decimal::ONE + band), false)
        } else {
            (
                reference * (Decimal::ONE - band),
                node.order_type == Some(OrderType::StopLimit),
            )
        };
        let check = |label: &str, value: Decimal| -> Result<()> {
            let through = if buys { value > bound } else { value < bound };
            if through {
                return Err(Error::RiskDenied(format!(
                    "{label} {value} to {side} {symbol} is more than {bps} bps through the market \
                     ({reference} {touch}); the collar allows {limit} {bound}",
                    side = if buys { "buy" } else { "sell" },
                    touch = if buys { "ask" } else { "bid" },
                    limit = if buys { "at most" } else { "at least" },
                    bound = bound.round_dp(4).normalize(),
                )));
            }
            Ok(())
        };
        check("Limit", price)?;
        if is_sell_stop_limit && let Some(stop_price) = node.stop_price {
            check("Stop", stop_price)?;
        }
    }
    Ok(())
}

/// The limit orders in `order` the collar judges: the order and its child
/// strategies, at every depth. A child waits for its trigger, but it then
/// prices against a market near this one.
fn limit_orders(order: &OrderRequest) -> Vec<&OrderRequest> {
    let mut found = Vec::new();
    if matches!(
        order.order_type,
        Some(
            OrderType::Limit
                | OrderType::LimitOnClose
                | OrderType::StopLimit
                | OrderType::NetDebit
                | OrderType::NetCredit
        )
    ) {
        found.push(order);
    }
    for child in &order.child_order_strategies {
        found.extend(limit_orders(child));
    }
    found
}

/// What a principal has submitted in the current trading day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayUsage {
    pub orders: u32,
    pub notional: Decimal,
}

/// The principal's daily budget and what it has used, as `check_order` and
/// `get_server_status` report it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyBudget {
    pub max_orders: Option<u32>,
    pub max_notional: Option<Decimal>,
    pub used: DayUsage,
}

/// Whether `policy` sets a daily budget.
pub(crate) fn has_budget(policy: &PrincipalPolicy) -> bool {
    policy.max_daily_orders.is_some() || policy.max_daily_notional.is_some()
}

/// Whether a submission record counts against the budget: anything that
/// may have produced an order. A submission the MCP path answered with a
/// definite failure (anything but `reconciliation_required` or an internal
/// fault), or the gateway recorded as rejected, produced none. The
/// dead-man switch reads the same records for the orders to cancel.
pub(crate) fn counts(record: &SubmissionRecord) -> bool {
    if !matches!(record.operation.as_str(), "place_order" | "replace_order") {
        return false;
    }
    match &record.outcome {
        Some(SubmissionOutcome::Rejected) => false,
        Some(SubmissionOutcome::Reconciled { evidence }) => !matches!(
            Dispatch::parse(evidence),
            Some(Dispatch::Failed { code: Some(code) })
                if !matches!(code, FailureCode::ReconciliationRequired | FailureCode::Internal)
        ),
        _ => true,
    }
}

/// The principal's submissions in the current New York trading day, less
/// `except` (the submission being judged).
pub async fn day_usage(
    audit: &OrderJournal,
    policy: &PrincipalPolicy,
    except: Option<&str>,
) -> Result<DayUsage> {
    let since = rustyschwab::paper::feed::trading_day_start(audit.database().clock().now());
    let records = audit
        .records_since(&policy.name, since.as_millisecond())
        .await?;
    let mut usage = DayUsage::default();
    for record in records
        .iter()
        .filter(|r| Some(r.attempt_id.as_str()) != except && counts(r))
    {
        usage.orders = usage.orders.saturating_add(1);
        usage.notional = usage
            .notional
            .saturating_add(notional(policy, &record.request["arguments"]));
    }
    Ok(usage)
}

/// The bounded notional of the order in `args`, as the policy computes it;
/// zero for one it cannot price (which it would not have dispatched).
pub(crate) fn notional(policy: &PrincipalPolicy, args: &Value) -> Decimal {
    policy::order_request(args)
        .ok()
        .and_then(|order| policy::exposure(&order, &policy.option_multipliers).ok())
        .map_or(Decimal::ZERO, |(_, notional)| notional)
}

/// Refuse a submission of `notional` that would take the principal past
/// its daily budget, given what it has `used`.
pub(crate) fn within_budget(
    policy: &PrincipalPolicy,
    used: DayUsage,
    notional: Decimal,
) -> Result<()> {
    if let Some(max) = policy.max_daily_orders
        && used.orders >= max.get()
    {
        return Err(Error::RiskDenied(format!(
            "This principal has submitted its {max} orders for the trading day; \
             the budget resets at midnight New York time"
        )));
    }
    if let Some(max) = policy.max_daily_notional
        && used.notional.saturating_add(notional) > max
    {
        return Err(Error::RiskDenied(format!(
            "Order notional {notional} would take this principal past its daily \
             {max} (used {used}); the budget resets at midnight New York time",
            used = used.notional
        )));
    }
    Ok(())
}

/// Refuse submission `attempt` of `operation` with `args` if it would take
/// the principal past its daily budget. Call it with the submission's audit
/// record open, so no other submission of the principal is in flight.
pub(crate) async fn check_budget(
    policy: &PrincipalPolicy,
    audit: &OrderJournal,
    operation: &str,
    args: &Value,
    attempt: &str,
) -> Result<()> {
    if !matches!(operation, "place_order" | "replace_order") || !has_budget(policy) {
        return Ok(());
    }
    let used = day_usage(audit, policy, Some(attempt)).await?;
    within_budget(policy, used, notional(policy, args))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy(extra: Value) -> PrincipalPolicy {
        let mut base = json!({"name": "desk", "token_sha256": "a".repeat(64),
            "tools": ["place_order"], "accounts": ["A"], "max_quantity": "100",
            "max_notional": "100000", "price_collar_bps": 500, "option_multipliers": {"AAPL  250117C00150000": "100"}});
        base.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    fn order(symbol: &str, asset: &str, instruction: &str, price: &str) -> OrderRequest {
        serde_json::from_value(json!({"orderStrategyType": "SINGLE", "orderType": "LIMIT",
            "session": "NORMAL", "duration": "DAY", "price": price,
            "orderLegCollection": [{"quantity": "1", "instruction": instruction,
                "instrument": {"symbol": symbol, "assetType": asset}}]}))
        .unwrap()
    }

    /// The day's budget counts what was submitted from New York midnight,
    /// by the audit journal's clock: a submission at midnight counts, one a
    /// millisecond before does not.
    #[tokio::test]
    async fn the_budget_counts_from_new_york_midnight_by_the_journals_clock() {
        use rustyschwab::clock::ManualClock;
        // Midnight in New York on 2027-01-15 (EST, five hours behind).
        let midnight: jiff::Timestamp = "2027-01-15T05:00:00Z".parse().unwrap();
        let clock = std::sync::Arc::new(ManualClock::new(midnight));
        let dir = tempfile::tempdir().unwrap();
        let audit = OrderJournal::with_clock(dir.path().join("desk.json"), clock.clone());
        let desk = policy(json!({}));
        for at in [midnight - jiff::SignedDuration::from_millis(1), midnight] {
            clock.set(at);
            let id = audit
                .begin_once(
                    "desk",
                    "place_order",
                    json!({"arguments": {"account_hash": "A",
                        "order": order("AAPL", "EQUITY", "BUY", "10")}}),
                    None,
                )
                .await
                .unwrap();
            audit
                .finish(&id, SubmissionOutcome::Accepted { order_id: None })
                .await
                .unwrap();
        }
        clock.set(midnight + jiff::SignedDuration::from_hours(12));
        let used = day_usage(&audit, &desk, None).await.unwrap();
        assert_eq!(used.orders, 1);
        assert_eq!(used.notional, Decimal::from(10));
    }

    #[test]
    fn symbol_lists_match_equities_and_option_underlyings() {
        let allow = policy(json!({"allowed_symbols": ["AAPL"], "denied_symbols": ["TSLA"]}));
        assert!(symbol_denial(&allow, &order("AAPL", "EQUITY", "BUY", "1")).is_none());
        let option = order("AAPL  250117C00150000", "OPTION", "BUY_TO_OPEN", "1");
        assert!(
            symbol_denial(&allow, &option).is_none(),
            "an option matches by its underlying"
        );
        let other = symbol_denial(&allow, &order("MSFT", "EQUITY", "BUY", "1")).unwrap();
        assert_eq!(other.code, FailureCode::NotPermitted);
        assert!(other.message.contains("not among"), "{}", other.message);
        let denied = symbol_denial(&allow, &order("TSLA", "EQUITY", "BUY", "1")).unwrap();
        assert!(denied.message.contains("denied"), "{}", denied.message);

        // A denial wins over an allowance, and reaches child strategies.
        let both = policy(json!({"allowed_symbols": ["AAPL"], "denied_symbols": ["AAPL"]}));
        assert!(symbol_denial(&both, &order("AAPL", "EQUITY", "BUY", "1")).is_some());
        let mut bracket = order("AAPL", "EQUITY", "BUY", "1");
        bracket.order_strategy_type = rustyschwab_types::trading::OrderStrategyType::Trigger;
        bracket.child_order_strategies = vec![order("TSLA", "EQUITY", "SELL", "1")];
        assert!(symbol_denial(&allow, &bracket).is_some());
        assert!(symbol_denial(&policy(json!({})), &bracket).is_none());
    }

    #[test]
    fn symbol_lists_must_be_upper_case() {
        let ok = ["AAPL".to_owned()].into_iter().collect();
        assert!(validate_symbols("allowed_symbols", &ok).is_ok());
        for bad in ["aapl", " AAPL", ""] {
            let set = [bad.to_owned()].into_iter().collect();
            assert!(
                validate_symbols("allowed_symbols", &set).is_err(),
                "{bad:?}"
            );
        }
    }

    fn record(
        operation: &str,
        args: Value,
        outcome: Option<SubmissionOutcome>,
    ) -> SubmissionRecord {
        SubmissionRecord {
            attempt_id: uuid::Uuid::new_v4().to_string(),
            account: "desk".into(),
            operation: operation.into(),
            request: json!({"arguments": args}),
            created_at: 0,
            outcome,
            dedup_key: None,
            armed: true,
        }
    }

    #[test]
    fn only_submissions_that_may_have_reached_the_venue_count() {
        let failed = |code| {
            Some(SubmissionOutcome::Reconciled {
                evidence: Dispatch::Failed { code: Some(code) }.evidence(),
            })
        };
        assert!(counts(&record("place_order", json!({}), None)));
        assert!(counts(&record(
            "replace_order",
            json!({}),
            Some(SubmissionOutcome::Reconciled {
                evidence: Dispatch::Completed { order_id: None }.evidence()
            })
        )));
        assert!(!counts(&record(
            "place_order",
            json!({}),
            failed(FailureCode::RiskDenied)
        )));
        assert!(!counts(&record(
            "place_order",
            json!({}),
            failed(FailureCode::InvalidArguments)
        )));
        assert!(!counts(&record(
            "place_order",
            json!({}),
            Some(SubmissionOutcome::Rejected)
        )));
        assert!(counts(&record(
            "place_order",
            json!({}),
            Some(SubmissionOutcome::Reconciled {
                evidence: Dispatch::Failed { code: None }.evidence()
            })
        )));
        assert!(counts(&record(
            "place_order",
            json!({}),
            failed(FailureCode::ReconciliationRequired)
        )));
        assert!(!counts(&record("cancel_order", json!({}), None)));
    }

    #[test]
    fn the_budget_bounds_orders_and_notional() {
        let capped = policy(json!({"max_daily_orders": 2, "max_daily_notional": "1000"}));
        let used = DayUsage {
            orders: 1,
            notional: Decimal::from(600),
        };
        assert!(within_budget(&capped, used, Decimal::from(400)).is_ok());
        let over = within_budget(&capped, used, Decimal::from(401)).unwrap_err();
        assert!(matches!(over, Error::RiskDenied(_)), "{over}");
        let spent = DayUsage {
            orders: 2,
            notional: Decimal::ZERO,
        };
        assert!(within_budget(&capped, spent, Decimal::ONE).is_err());
        assert!(within_budget(&policy(json!({})), spent, Decimal::from(u32::MAX)).is_ok());
    }

    #[tokio::test]
    async fn stop_limit_orders_are_collared_against_the_market() {
        use rustyschwab::paper::{
            MODEL_VERSION, PaperAccountConfig, PaperBroker, PaperClockMode, PaperConfig,
            PaperEvent, PaperEventKind,
        };
        use rustyschwab::risk::PortfolioLimits;
        use std::collections::{BTreeMap, HashMap};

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
        let limits = PortfolioLimits {
            max_open_quantity: Decimal::from(1000),
            max_open_notional: Decimal::from(1_000_000),
            max_position_quantity: Decimal::from(1000),
            max_snapshot_age_ms: 60_000,
            max_daily_loss: None,
            option_multipliers: HashMap::new(),
        };
        let mut accounts = BTreeMap::new();
        accounts.insert(
            "paper-a".into(),
            PaperAccountConfig {
                initial_cash: Decimal::from(100_000),
                limits,
            },
        );
        let broker = PaperBroker::open(
            state_dir.join("paper.sqlite3"),
            PaperConfig {
                model_version: MODEL_VERSION.into(),
                clock: PaperClockMode::Replay,
                accounts,
                execution_latency_ms: 0,
                cancel_latency_ms: 0,
                quote_max_age_ms: 60_000,
                slippage_bps: Decimal::ZERO,
                market_collar_bps: Decimal::from(500),
                fee_per_share: Decimal::ZERO,
                fee_bps: Decimal::ZERO,
                sell_fee_bps: Decimal::ZERO,
                sell_fee_per_share: Decimal::ZERO,
                sell_fee_per_share_cap: None,
                max_working_orders: 100,
                settlement_required: false,
                settlement_calendar: BTreeMap::new(),
            },
        )
        .await
        .unwrap();
        broker
            .apply(PaperEvent {
                sequence: 1,
                at_ms: 1_767_625_200_000,
                kind: PaperEventKind::Session {
                    session_id: "session-1".into(),
                    open: true,
                },
            })
            .await
            .unwrap();
        broker
            .apply(PaperEvent {
                sequence: 2,
                at_ms: 1_767_625_200_000,
                kind: PaperEventKind::Quote {
                    symbol: "AAPL".into(),
                    bid: Decimal::from(200),
                    ask: Decimal::new(2005, 1),
                    bid_size: Decimal::from(100),
                    ask_size: Decimal::from(100),
                    source_at_ms: 1_767_625_200_000,
                },
            })
            .await
            .unwrap();

        let desk = policy(json!({"price_collar_bps": 500}));
        let stop_limit = |instruction: &str, stop_price: &str, price: &str| {
            json!({
                "account_hash": "A",
                "order": {
                    "orderStrategyType": "SINGLE",
                    "orderType": "STOP_LIMIT",
                    "session": "NORMAL",
                    "duration": "DAY",
                    "stopPrice": stop_price,
                    "price": price,
                    "orderLegCollection": [{
                        "quantity": "1",
                        "instruction": instruction,
                        "instrument": {"symbol": "AAPL", "assetType": "EQUITY"}
                    }]
                }
            })
        };

        // Marketable SELL STOP_LIMIT at $0.01/$0.01 on a $200 stock must be rejected.
        let now_ms = 1_767_625_200_000;
        let err = check_collar(&desk, &broker, &stop_limit("SELL", "0.01", "0.01"), now_ms)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::RiskDenied(_)), "{err}");
        // Low limit price only -> rejected.
        let err = check_collar(&desk, &broker, &stop_limit("SELL", "195", "0.01"), now_ms)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::RiskDenied(_)), "{err}");
        // Low stop price only -> rejected.
        let err = check_collar(&desk, &broker, &stop_limit("SELL", "0.01", "195"), now_ms)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::RiskDenied(_)), "{err}");
        // Within 5% collar ($190 floor) -> allowed.
        check_collar(&desk, &broker, &stop_limit("SELL", "195", "190"), now_ms)
            .await
            .unwrap();
        // BUY STOP_LIMIT checks limit price against ask ($210 ceiling).
        let err = check_collar(&desk, &broker, &stop_limit("BUY", "205", "250"), now_ms)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::RiskDenied(_)), "{err}");
        check_collar(&desk, &broker, &stop_limit("BUY", "205", "210"), now_ms)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn live_collar_rejects_stale_and_missing_timestamp_and_checks_net_spreads() {
        use rustyschwab::broker::Touch;
        struct LiveQuoteStub(std::collections::HashMap<String, Touch>);
        #[async_trait::async_trait]
        impl TradingBackend for LiveQuoteStub {
            fn mode(&self) -> &'static str {
                "live"
            }
            fn execution_store(
                &self,
            ) -> std::sync::Arc<dyn rustyschwab::execution::ExecutionStore> {
                panic!("unused in collar test")
            }
            fn coordinator(&self) -> std::sync::Arc<dyn rustyschwab::coordination::Coordinator> {
                panic!("unused in collar test")
            }
            fn principal_journal_path(&self, _digest: &str) -> std::path::PathBuf {
                panic!("unused in collar test")
            }
            fn begin_drain(&self) {}
            async fn readiness(
                &self,
                _accounts: &[String],
                _max_age_ms: i64,
            ) -> Result<rustyschwab::readiness::Readiness> {
                panic!("unused in collar test")
            }
            async fn place_order_fenced(
                &self,
                _account: &str,
                _order: &OrderRequest,
                _lease: &rustyschwab::coordination::Lease,
            ) -> Result<rustyschwab_types::trading::OrderSubmitResponse> {
                panic!("unused in collar test")
            }
            async fn replace_order_fenced(
                &self,
                _account: &str,
                _id: &str,
                _order: &OrderRequest,
                _lease: &rustyschwab::coordination::Lease,
            ) -> Result<rustyschwab_types::trading::OrderSubmitResponse> {
                panic!("unused in collar test")
            }
            async fn cancel_order(&self, _account: &str, _id: &str) -> Result<()> {
                panic!("unused in collar test")
            }
            async fn working_orders(&self, _account: &str) -> Result<Vec<String>> {
                panic!("unused in collar test")
            }
            async fn submission_admission(&self) -> Result<()> {
                panic!("unused in collar test")
            }
            async fn check_risk(
                &self,
                _account: &str,
                _order: &OrderRequest,
                _replaces: Option<&str>,
            ) -> Result<()> {
                panic!("unused in collar test")
            }
            async fn touch(&self, symbol: &str) -> Result<Option<Touch>> {
                Ok(self.0.get(symbol).copied())
            }
        }
        let desk = policy(json!({"price_collar_bps": 500}));
        let order = json!({
            "account_hash": "A",
            "order": {
                "orderStrategyType": "SINGLE",
                "orderType": "LIMIT",
                "session": "NORMAL",
                "duration": "DAY",
                "price": "100",
                "orderLegCollection": [{
                    "quantity": "1",
                    "instruction": "BUY",
                    "instrument": {"symbol": "AAPL", "assetType": "EQUITY"}
                }]
            }
        });
        // Fixed synthetic backend clock (independent of wall clock).
        let now = 1_800_000_000_000_i64;
        let stub = |entries: Vec<(&str, Touch)>| {
            LiveQuoteStub(
                entries
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect(),
            )
        };
        let mut missing_ts = Touch::default();
        missing_ts.ask = Some(Decimal::from(100));
        missing_ts.quote_time_ms = None;
        let err = check_collar(&desk, &stub(vec![("AAPL", missing_ts)]), &order, now)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::RiskDenied(m) if m.contains("no timestamp")),
            "{err}"
        );
        let mut stale_touch = Touch::default();
        stale_touch.ask = Some(Decimal::from(100));
        stale_touch.quote_time_ms = Some(now - MAX_LIVE_COLLAR_QUOTE_AGE_MS - 1_000);
        let err = check_collar(&desk, &stub(vec![("AAPL", stale_touch)]), &order, now)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::RiskDenied(m) if m.contains("stale")),
            "{err}"
        );
        let mut fresh_touch = Touch::default();
        fresh_touch.ask = Some(Decimal::from(100));
        fresh_touch.quote_time_ms = Some(now);
        check_collar(&desk, &stub(vec![("AAPL", fresh_touch)]), &order, now)
            .await
            .unwrap();

        // Multi-leg NET_CREDIT and NET_DEBIT synthetic far-side collar checks.
        const C100: &str = "XYZ   260116C00100000";
        const C105: &str = "XYZ   260116C00105000";
        let mut c100 = Touch::default();
        c100.bid = Some(Decimal::new(200, 2)); // 2.00
        c100.ask = Some(Decimal::new(210, 2)); // 2.10
        c100.quote_time_ms = Some(now);
        let mut c105 = Touch::default();
        c105.bid = Some(Decimal::new(50, 2)); // 0.50
        c105.ask = Some(Decimal::new(60, 2)); // 0.60
        c105.quote_time_ms = Some(now);
        let spread = |order_type: &str, price: &str, sell_short: bool| {
            let (i1, i2) = if sell_short {
                ("SELL_TO_OPEN", "BUY_TO_OPEN")
            } else {
                ("BUY_TO_OPEN", "SELL_TO_OPEN")
            };
            json!({
                "account_hash": "A",
                "order": {
                    "orderStrategyType": "SINGLE",
                    "orderType": order_type,
                    "session": "NORMAL",
                    "duration": "DAY",
                    "price": price,
                    "orderLegCollection": [
                        {"quantity": 2, "instruction": i1, "instrument": {"symbol": C100, "assetType": "OPTION"}},
                        {"quantity": 2, "instruction": i2, "instrument": {"symbol": C105, "assetType": "OPTION"}}
                    ]
                }
            })
        };
        let market = stub(vec![(C100, c100), (C105, c105)]);
        // Synthetic far-side NET_CREDIT = 2.00 - 0.60 = 1.40; 5% floor = 1.33.
        check_collar(&desk, &market, &spread("NET_CREDIT", "1.33", true), now)
            .await
            .unwrap();
        let err = check_collar(&desk, &market, &spread("NET_CREDIT", "1.00", true), now)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::RiskDenied(_)), "{err}");
        // Synthetic far-side NET_DEBIT = 2.10 - 0.50 = 1.60; 5% cap = 1.68.
        check_collar(&desk, &market, &spread("NET_DEBIT", "1.68", false), now)
            .await
            .unwrap();
        let err = check_collar(&desk, &market, &spread("NET_DEBIT", "2.00", false), now)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::RiskDenied(_)), "{err}");
        // Unquotable leg fails closed.
        let err = check_collar(
            &desk,
            &stub(vec![(C100, c100)]),
            &spread("NET_DEBIT", "1.50", false),
            now,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Error::RiskDenied(_)), "{err}");
    }
}
