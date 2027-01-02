//! The most an option strategy can lose, held to expiration.
//!
//! A spread's legs on one underlying and one expiration have a payoff at
//! expiration that is piecewise linear in the underlying's price, with its
//! kinks at the strikes. Its worst case is therefore at a price of zero, at
//! a strike, or, when more calls are sold than bought, without bound as the
//! price rises. The net premium is paid (`NET_DEBIT`) or received
//! (`NET_CREDIT`) once per spread unit: the greatest common divisor of the
//! leg quantities, since a 1×2 ratio of five units is legs of 5 and 10.
//!
//! This judges the order as a position opened at its limit and held to
//! expiration. It does not model early assignment (an American short leg
//! assigned while its long hedge is not exercised, which the hedge still
//! bounds), dividends, or legs at different expirations, which need a
//! pricing model and are refused.
use super::{OptionSymbol, OrderInstruction, OrderRequest, OrderStrategyType, OrderType};
use crate::common::{AssetType, PutCall};
use crate::validation::{ValidationError, ValidationErrorKind as K};
use rust_decimal::Decimal;
use std::collections::{BTreeSet, HashMap};

/// Most legs accepted by [`defined_risk`].
const MAX_DEFINED_RISK_LEGS: usize = 32;

/// What [`defined_risk`] finds an option strategy can lose.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DefinedRisk {
    /// The legs' common underlying.
    pub underlying: String,
    /// Contracts across every leg.
    pub contracts: Decimal,
    /// The most the strategy can lose at expiration, premium included,
    /// in the account's currency; never negative.
    pub max_loss: Decimal,
}

/// The most `order`, a strategy of option legs on one underlying and one
/// expiration priced `NET_DEBIT`, `NET_CREDIT` or `NET_ZERO`, can lose held
/// to expiration. `multiplier` gives each leg's deliverable per contract
/// (100 for a standard contract); every leg must have the same one.
///
/// Refused, with the reason and the field at fault where there is one: a
/// leg that is not an option or not in OSI form, mixed underlyings or
/// expirations, fractional or mixed multipliers, a missing or non-positive
/// net price, an instruction that is not `BUY_TO_OPEN` or `SELL_TO_OPEN`,
/// opposing legs on the same option symbol, and a strategy whose loss has
/// no bound.
pub fn defined_risk(
    order: &OrderRequest,
    multiplier: impl Fn(&str) -> Option<Decimal>,
) -> Result<DefinedRisk, ValidationError> {
    let refuse =
        |kind, field: Option<&str>, message: &str| Err(ValidationError::new(kind, field, message));
    if order.order_strategy_type != OrderStrategyType::Single {
        return refuse(
            K::Unsupported,
            Some("orderStrategyType"),
            "Defined risk applies to SINGLE option strategies only",
        );
    }
    if !order.child_order_strategies.is_empty() {
        return refuse(
            K::Unsupported,
            Some("childOrderStrategies"),
            "Defined risk does not evaluate child order strategies",
        );
    }
    let legs = &order.order_leg_collection;
    if legs.len() < 2 {
        return refuse(
            K::Structure,
            Some("orderLegCollection"),
            "A strategy needs at least two legs",
        );
    }
    if legs.len() > MAX_DEFINED_RISK_LEGS {
        return refuse(
            K::Structure,
            Some("orderLegCollection"),
            "A strategy exceeds the maximum supported leg count",
        );
    }
    let mut parsed = Vec::with_capacity(legs.len());
    let mut sides: HashMap<&str, Decimal> = HashMap::with_capacity(legs.len());
    let mut contract = None;
    for (index, leg) in legs.iter().enumerate() {
        let at = |field: &str| format!("orderLegCollection[{index}].{field}");
        if leg.instrument.asset_type != AssetType::Option {
            return refuse(
                K::Unsupported,
                Some(&at("instrument.assetType")),
                "Defined risk is computed for option legs only",
            );
        }
        let symbol: OptionSymbol = leg
            .instrument
            .symbol
            .parse()
            .map_err(|e: ValidationError| e.within(&at("instrument.symbol")))?;
        let Some(size) = multiplier(&leg.instrument.symbol).filter(|m| *m > Decimal::ZERO) else {
            return refuse(
                K::Missing,
                None,
                "Option contract requires an operator-verified multiplier",
            );
        };
        if !size.fract().is_zero() {
            return refuse(
                K::NotWhole,
                None,
                "Option contract multiplier must be a whole number",
            );
        }
        if *contract.get_or_insert(size) != size {
            return refuse(
                K::Structure,
                None,
                "A strategy's legs must share one contract multiplier",
            );
        }
        let sign = match leg.instruction {
            OrderInstruction::BuyToOpen => Decimal::ONE,
            OrderInstruction::SellToOpen => Decimal::NEGATIVE_ONE,
            _ => {
                return refuse(
                    K::Unsupported,
                    Some(&at("instruction")),
                    "Defined risk accepts BUY_TO_OPEN and SELL_TO_OPEN option legs only",
                );
            }
        };
        if let Some(&prev_sign) = sides.get(leg.instrument.symbol.as_str()) {
            if prev_sign != sign {
                return refuse(
                    K::Structure,
                    Some(&format!("orderLegCollection[{index}]")),
                    "Opposing legs on the same option symbol are not allowed",
                );
            }
        } else {
            sides.insert(leg.instrument.symbol.as_str(), sign);
        }
        if leg.quantity <= Decimal::ZERO || !leg.quantity.fract().is_zero() {
            return refuse(
                K::NotWhole,
                Some(&at("quantity")),
                "Leg quantities must be whole contracts",
            );
        }
        parsed.push((symbol, sign, leg.quantity));
    }
    let (first, _, _) = &parsed[0];
    if parsed
        .iter()
        .any(|(s, _, _)| s.underlying() != first.underlying())
    {
        return refuse(
            K::Structure,
            Some("orderLegCollection"),
            "A strategy's legs must share one underlying",
        );
    }
    if parsed
        .iter()
        .any(|(s, _, _)| s.expiration() != first.expiration())
    {
        return refuse(
            K::Unsupported,
            Some("orderLegCollection"),
            "Legs at different expirations need a pricing model to bound",
        );
    }
    let multiplier = contract.unwrap_or(Decimal::ONE);
    let overflow = || ValidationError::new(K::OutOfRange, None, "Strategy arithmetic overflow");

    // Net premium: positive when paid.
    let mut units = parsed[0].2.trunc();
    for &(_, _, q) in &parsed[1..] {
        units = gcd(units, q.trunc()).ok_or_else(overflow)?;
    }
    if let Some(order_qty) = order.quantity
        && order_qty != units
    {
        return refuse(
            K::Structure,
            Some("quantity"),
            "quantity must equal the greatest common divisor of the leg quantities",
        );
    }
    let per_unit = match order.order_type {
        Some(OrderType::NetZero) => Decimal::ZERO,
        Some(kind @ (OrderType::NetDebit | OrderType::NetCredit)) => {
            let Some(price) = order.price.filter(|p| *p > Decimal::ZERO) else {
                return refuse(
                    K::OutOfRange,
                    Some("price"),
                    "A net-priced strategy needs a positive price",
                );
            };
            if kind == OrderType::NetDebit {
                price
            } else {
                -price
            }
        }
        _ => {
            return refuse(
                K::Unsupported,
                Some("orderType"),
                "A strategy is priced NET_DEBIT, NET_CREDIT or NET_ZERO",
            );
        }
    };
    let premium = per_unit
        .checked_mul(units)
        .and_then(|v| v.checked_mul(multiplier))
        .ok_or_else(overflow)?;

    // Selling more calls than are bought loses without bound as the price rises.
    let call_slope: Decimal = parsed
        .iter()
        .filter(|(s, _, _)| s.put_call() == PutCall::Call)
        .try_fold(Decimal::ZERO, |sum, (_, sign, q)| {
            sign.checked_mul(*q).and_then(|v| sum.checked_add(v))
        })
        .ok_or_else(overflow)?;
    if call_slope < Decimal::ZERO {
        return refuse(
            K::Unsupported,
            Some("orderLegCollection"),
            "The strategy sells more calls than it buys; its loss has no bound",
        );
    }

    // The payoff at expiration, at zero and at every strike.
    let payoff = |price: Decimal| -> Result<Decimal, ValidationError> {
        parsed.iter().try_fold(Decimal::ZERO, |sum, (s, sign, q)| {
            let intrinsic = match s.put_call() {
                PutCall::Call => (price - s.strike()).max(Decimal::ZERO),
                PutCall::Put => (s.strike() - price).max(Decimal::ZERO),
            };
            intrinsic
                .checked_mul(*q)
                .and_then(|v| v.checked_mul(multiplier))
                .and_then(|v| sum.checked_add(*sign * v))
                .ok_or_else(overflow)
        })
    };
    let mut worst = Decimal::ZERO;
    let mut points = BTreeSet::new();
    points.insert(Decimal::ZERO);
    for (s, _, _) in &parsed {
        points.insert(s.strike());
    }
    for price in points {
        let loss = premium.checked_sub(payoff(price)?).ok_or_else(overflow)?;
        worst = worst.max(loss);
    }
    let contracts = parsed
        .iter()
        .try_fold(Decimal::ZERO, |sum, (_, _, q)| sum.checked_add(*q))
        .ok_or_else(overflow)?;
    Ok(DefinedRisk {
        underlying: first.underlying().to_owned(),
        contracts,
        max_loss: worst,
    })
}

fn gcd(a: Decimal, b: Decimal) -> Option<Decimal> {
    let (mut a, mut b) = (a.abs(), b.abs());
    while !b.is_zero() {
        let rem = a.checked_rem(b)?;
        (a, b) = (b, rem);
    }
    Some(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spread(kind: &str, price: Option<&str>, legs: &[(&str, &str, u32)]) -> OrderRequest {
        let legs: Vec<_> = legs
            .iter()
            .map(|(instruction, symbol, quantity)| {
                json!({"instruction": instruction, "quantity": quantity,
                    "instrument": {"symbol": symbol, "assetType": "OPTION"}})
            })
            .collect();
        let mut order = json!({"orderStrategyType": "SINGLE", "orderType": kind,
            "session": "NORMAL", "duration": "DAY", "orderLegCollection": legs});
        if let Some(price) = price {
            order["price"] = json!(price);
        }
        serde_json::from_value(order).unwrap()
    }
    const C100: &str = "XYZ   260116C00100000";
    const C105: &str = "XYZ   260116C00105000";
    const C110: &str = "XYZ   260116C00110000";
    const P90: &str = "XYZ   260116P00090000";
    const P95: &str = "XYZ   260116P00095000";
    fn hundred(_: &str) -> Option<Decimal> {
        Some(Decimal::from(100))
    }
    fn loss(order: &OrderRequest) -> Decimal {
        defined_risk(order, hundred).unwrap().max_loss
    }

    #[test]
    fn a_debit_vertical_risks_its_debit() {
        let bull = spread(
            "NET_DEBIT",
            Some("2"),
            &[("BUY_TO_OPEN", C100, 3), ("SELL_TO_OPEN", C105, 3)],
        );
        let risk = defined_risk(&bull, hundred).unwrap();
        assert_eq!(risk.max_loss, Decimal::from(600));
        assert_eq!(risk.contracts, Decimal::from(6));
        assert_eq!(risk.underlying, "XYZ");
    }

    #[test]
    fn a_credit_vertical_risks_its_width_less_the_credit() {
        let bear = spread(
            "NET_CREDIT",
            Some("1.5"),
            &[("SELL_TO_OPEN", C100, 2), ("BUY_TO_OPEN", C105, 2)],
        );
        // (5 - 1.5) × 100 × 2
        assert_eq!(loss(&bear), Decimal::from(700));
        let puts = spread(
            "NET_CREDIT",
            Some("1"),
            &[("SELL_TO_OPEN", P95, 1), ("BUY_TO_OPEN", P90, 1)],
        );
        assert_eq!(loss(&puts), Decimal::from(400));
    }

    #[test]
    fn an_iron_condor_risks_its_wider_wing_less_the_credit() {
        let condor = spread(
            "NET_CREDIT",
            Some("1.2"),
            &[
                ("BUY_TO_OPEN", P90, 1),
                ("SELL_TO_OPEN", P95, 1),
                ("SELL_TO_OPEN", C105, 1),
                ("BUY_TO_OPEN", C110, 1),
            ],
        );
        assert_eq!(loss(&condor), Decimal::from(380));
    }

    #[test]
    fn a_butterfly_and_a_ratio_count_premium_per_unit() {
        let fly = spread(
            "NET_DEBIT",
            Some("0.8"),
            &[
                ("BUY_TO_OPEN", C100, 1),
                ("SELL_TO_OPEN", C105, 2),
                ("BUY_TO_OPEN", C110, 1),
            ],
        );
        assert_eq!(loss(&fly), Decimal::from(80));
        // Five units of buy one 100 call, sell two 105 calls, buy one 110
        // call: legs of 5, 10, 5.
        let five = spread(
            "NET_DEBIT",
            Some("0.8"),
            &[
                ("BUY_TO_OPEN", C100, 5),
                ("SELL_TO_OPEN", C105, 10),
                ("BUY_TO_OPEN", C110, 5),
            ],
        );
        assert_eq!(loss(&five), Decimal::from(400));
        // A credit received at zero cost to close still never risks less
        // than nothing.
        let free = spread(
            "NET_CREDIT",
            Some("10"),
            &[("SELL_TO_OPEN", C100, 1), ("BUY_TO_OPEN", C105, 1)],
        );
        assert_eq!(loss(&free), Decimal::ZERO);
        // A put ratio's loss is bounded at a price of zero: owning the 95
        // put and short two 90 puts loses 2 × 90 - 95 = 85 a share, less
        // the 0.50 credit.
        let ratio = spread(
            "NET_CREDIT",
            Some("0.5"),
            &[("BUY_TO_OPEN", P95, 1), ("SELL_TO_OPEN", P90, 2)],
        );
        assert_eq!(loss(&ratio), Decimal::from(8450));
    }

    #[test]
    fn unbounded_or_unpriceable_strategies_are_refused() {
        let naked = spread(
            "NET_CREDIT",
            Some("1"),
            &[("SELL_TO_OPEN", C100, 2), ("BUY_TO_OPEN", C105, 1)],
        );
        let unbounded = defined_risk(&naked, hundred).unwrap_err();
        assert!(unbounded.message().contains("no bound"), "{unbounded}");
        assert_eq!(unbounded.kind(), K::Unsupported);
        let calendar = spread(
            "NET_DEBIT",
            Some("1"),
            &[
                ("SELL_TO_OPEN", C100, 1),
                ("BUY_TO_OPEN", "XYZ   260220C00100000", 1),
            ],
        );
        assert!(
            defined_risk(&calendar, hundred)
                .unwrap_err()
                .message()
                .contains("different expirations")
        );
        let unpriced = spread(
            "NET_DEBIT",
            None,
            &[("BUY_TO_OPEN", C100, 1), ("SELL_TO_OPEN", C105, 1)],
        );
        assert_eq!(
            defined_risk(&unpriced, hundred).unwrap_err().field(),
            Some("price")
        );
        let mixed = |symbol: &str| {
            (symbol == C105)
                .then(|| Decimal::from(10))
                .or(Some(Decimal::from(100)))
        };
        let vertical = spread(
            "NET_DEBIT",
            Some("1"),
            &[("BUY_TO_OPEN", C100, 1), ("SELL_TO_OPEN", C105, 1)],
        );
        assert!(defined_risk(&vertical, mixed).is_err());
        assert!(defined_risk(&vertical, |_| None).is_err());
    }

    #[test]
    fn fractional_option_leg_quantity_is_refused_as_not_whole() {
        let mut fractional = spread(
            "NET_DEBIT",
            Some("1"),
            &[("BUY_TO_OPEN", C100, 1), ("SELL_TO_OPEN", C105, 1)],
        );
        fractional.order_leg_collection[0].quantity = Decimal::new(15, 1);
        let err = defined_risk(&fractional, hundred).unwrap_err();
        assert_eq!(err.kind(), K::NotWhole);
    }

    #[test]
    fn fractional_option_contract_multiplier_is_refused_as_not_whole() {
        let vertical = spread(
            "NET_DEBIT",
            Some("1"),
            &[("BUY_TO_OPEN", C100, 1), ("SELL_TO_OPEN", C105, 1)],
        );
        let err = defined_risk(&vertical, |_| Some(Decimal::new(105, 1))).unwrap_err();
        assert_eq!(err.kind(), K::NotWhole);
    }

    #[test]
    fn defined_risk_enforces_strategy_shape_unit_count_and_leg_cap() {
        let vertical = spread(
            "NET_DEBIT",
            Some("1"),
            &[("BUY_TO_OPEN", C100, 4), ("SELL_TO_OPEN", C105, 2)],
        );
        // Unit count must equal gcd(2, 4) = 2.
        let mut wrong_qty = vertical.clone();
        wrong_qty.quantity = Some(Decimal::ONE);
        assert_eq!(
            defined_risk(&wrong_qty, hundred).unwrap_err().field(),
            Some("quantity")
        );
        let mut ok_qty = vertical.clone();
        ok_qty.quantity = Some(Decimal::from(2));
        assert!(defined_risk(&ok_qty, hundred).is_ok());

        // Single-leg rejected.
        let single = spread("NET_DEBIT", Some("1"), &[("BUY_TO_OPEN", C100, 1)]);
        assert_eq!(
            defined_risk(&single, hundred).unwrap_err().kind(),
            K::Structure
        );

        // Non-Single strategy rejected.
        let mut trigger = vertical.clone();
        trigger.order_strategy_type = OrderStrategyType::Trigger;
        assert_eq!(
            defined_risk(&trigger, hundred).unwrap_err().kind(),
            K::Unsupported
        );

        // Non-empty child strategies rejected.
        let mut with_child = vertical.clone();
        with_child.child_order_strategies.push(vertical.clone());
        assert_eq!(
            defined_risk(&with_child, hundred).unwrap_err().field(),
            Some("childOrderStrategies")
        );

        // Exceeding MAX_DEFINED_RISK_LEGS rejected.
        let many: Vec<_> = (0..=MAX_DEFINED_RISK_LEGS)
            .map(|i| {
                let sym = format!("XYZ   260116C{:08}", 100_000 + i * 1000);
                serde_json::json!({"instruction": "BUY_TO_OPEN", "quantity": 1,
                    "instrument": {"symbol": sym, "assetType": "OPTION"}})
            })
            .collect();
        let too_many: OrderRequest = serde_json::from_value(serde_json::json!({
            "orderStrategyType": "SINGLE", "orderType": "NET_DEBIT",
            "session": "NORMAL", "duration": "DAY", "price": "1",
            "orderLegCollection": many
        }))
        .unwrap();
        assert_eq!(
            defined_risk(&too_many, hundred).unwrap_err().kind(),
            K::Structure
        );
    }

    #[test]
    fn closing_legs_and_opposing_same_symbol_legs_are_refused() {
        for closing in ["BUY_TO_CLOSE", "SELL_TO_CLOSE"] {
            let spoofed = spread(
                "NET_CREDIT",
                Some("1"),
                &[("SELL_TO_OPEN", C100, 1), (closing, C105, 1)],
            );
            let err = defined_risk(&spoofed, hundred).unwrap_err();
            assert_eq!(err.kind(), K::Unsupported, "{closing}: {err}");
            assert_eq!(err.field(), Some("orderLegCollection[1].instruction"));
        }

        let equity_like = spread(
            "NET_DEBIT",
            Some("1"),
            &[("BUY", C100, 1), ("SELL", C105, 1)],
        );
        let err = defined_risk(&equity_like, hundred).unwrap_err();
        assert_eq!(err.kind(), K::Unsupported);
        assert_eq!(err.field(), Some("orderLegCollection[0].instruction"));

        let opposing = spread(
            "NET_DEBIT",
            Some("1"),
            &[("BUY_TO_OPEN", C100, 1), ("SELL_TO_OPEN", C100, 1)],
        );
        let err = defined_risk(&opposing, hundred).unwrap_err();
        assert_eq!(err.kind(), K::Structure);
        assert_eq!(err.field(), Some("orderLegCollection[1]"));
    }
}
