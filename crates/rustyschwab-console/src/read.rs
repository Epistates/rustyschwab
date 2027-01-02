//! Views built from the JSON Schwab (or the paper venue) reports, read by
//! field so a missing or added field never hides the rest.

use rust_decimal::{Decimal, prelude::ToPrimitive};
use rustyschwab::types::trading::OrderStatus;
use serde_json::Value;

use crate::snapshot::{AccountView, OrderView, PositionView, QuoteView};

fn number(value: &Value, pointer: &str) -> Option<f64> {
    let field = value.pointer(pointer)?;
    field
        .as_f64()
        .or_else(|| field.as_str().and_then(|s| s.parse().ok()))
        .filter(|v| v.is_finite())
}

fn decimal(value: &Value, pointer: &str) -> Option<Decimal> {
    let field = value.pointer(pointer)?;
    match field {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.to_string().parse().ok(),
        _ => None,
    }
}

fn text(value: &Value, pointer: &str) -> Option<String> {
    let field = value.pointer(pointer)?;
    field
        .as_str()
        .map(str::to_owned)
        .or_else(|| field.as_i64().map(|n| n.to_string()))
}

/// The sum of `values` in exact `Decimal`, rounded to cents; `None` when none is present.
fn sum(values: impl Iterator<Item = Option<Decimal>>) -> Option<f64> {
    values
        .flatten()
        .fold(None, |total: Option<Decimal>, v| {
            Some(total.unwrap_or(Decimal::ZERO) + v)
        })
        .and_then(|total| total.round_dp(2).to_f64())
}

/// An account from Schwab's account JSON (`{"securitiesAccount": ...}`).
pub(crate) fn account(hash: &str, account: &Value) -> AccountView {
    let securities = &account["securitiesAccount"];
    let raw_positions = securities["positions"].as_array();
    let positions: Vec<PositionView> = raw_positions
        .map(|positions| positions.iter().map(position).collect())
        .unwrap_or_default();
    let balance = |field: &str| number(securities, &format!("/currentBalances/{field}"));
    let number = text(securities, "/accountNumber").unwrap_or_default();
    let masked_number = if number.is_empty() {
        rustyschwab::utils::mask_account(hash)
    } else if number.chars().count() <= 4 {
        "****".to_owned()
    } else {
        let last4: String = number
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("…{last4}")
    };
    AccountView {
        hash: hash.to_owned(),
        number: masked_number,
        liquidation_value: balance("liquidationValue"),
        cash: balance("cashBalance"),
        buying_power: balance("buyingPower").or_else(|| balance("cashAvailableForTrading")),
        day_pnl: raw_positions
            .and_then(|ps| sum(ps.iter().map(|p| decimal(p, "/currentDayProfitLoss")))),
        open_pnl: raw_positions.and_then(|ps| {
            sum(ps.iter().map(|p| {
                match (
                    decimal(p, "/longOpenProfitLoss"),
                    decimal(p, "/shortOpenProfitLoss"),
                ) {
                    (None, None) => None,
                    (l, s) => Some(l.unwrap_or(Decimal::ZERO) + s.unwrap_or(Decimal::ZERO)),
                }
            }))
        }),
        positions,
        observed_at: None,
    }
}

fn position(position: &Value) -> PositionView {
    let long = number(position, "/longQuantity").unwrap_or(0.0);
    let short = number(position, "/shortQuantity").unwrap_or(0.0);
    let open = sum([
        decimal(position, "/longOpenProfitLoss"),
        decimal(position, "/shortOpenProfitLoss"),
    ]
    .into_iter());
    PositionView {
        symbol: text(position, "/instrument/symbol").unwrap_or_else(|| "?".into()),
        quantity: long - short,
        average_price: number(position, "/averagePrice"),
        market_value: number(position, "/marketValue"),
        day_pnl: number(position, "/currentDayProfitLoss"),
        open_pnl: open,
    }
}

/// Whether Schwab may still change an order in `status`.
pub(crate) fn working(status: &str) -> bool {
    serde_json::from_value::<OrderStatus>(Value::String(status.to_owned()))
        .is_ok_and(|s| s.is_working())
}

/// Maximum nesting depth when flattening `childOrderStrategies`.
pub(crate) const MAX_ORDER_DEPTH: usize = 16;

/// `order` and the children of its strategy, flattened, in that order.
pub(crate) fn orders(account: &str, order: &Value, into: &mut Vec<OrderView>) {
    orders_with_depth(account, order, into, 0);
}

fn orders_with_depth(account: &str, order: &Value, into: &mut Vec<OrderView>, depth: usize) {
    if depth > MAX_ORDER_DEPTH {
        return;
    }
    if let Some(id) = text(order, "/orderId") {
        let mut leg_symbols = Vec::new();
        let legs = order["orderLegCollection"]
            .as_array()
            .map(|legs| {
                legs.iter()
                    .map(|leg| {
                        let quantity = number(leg, "/quantity")
                            .map(|q| format!(" {q}"))
                            .unwrap_or_default();
                        let symbol = text(leg, "/instrument/symbol").unwrap_or_default();
                        if !symbol.is_empty() && !leg_symbols.contains(&symbol) {
                            leg_symbols.push(symbol.clone());
                        }
                        format!(
                            "{}{quantity} {symbol}",
                            text(leg, "/instruction").unwrap_or_default(),
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" / ")
            })
            .unwrap_or_default();
        let status = text(order, "/status").unwrap_or_else(|| "?".into());
        into.push(OrderView {
            account: account.to_owned(),
            order_id: id,
            principal: None,
            working: working(&status),
            status,
            legs,
            leg_symbols,
            order_type: text(order, "/orderType").unwrap_or_default(),
            price: number(order, "/price"),
            stop_price: number(order, "/stopPrice"),
            quantity: number(order, "/quantity"),
            filled: number(order, "/filledQuantity"),
            entered: text(order, "/enteredTime"),
        });
    }
    if depth < MAX_ORDER_DEPTH
        && let Some(children) = order["childOrderStrategies"].as_array()
    {
        for child in children {
            orders_with_depth(account, child, into, depth + 1);
        }
    }
}

/// The symbol's quote from a quotes response (`{"AAPL": {"quote": ...}}`).
pub(crate) fn quote(symbol: &str, quotes: &Value) -> Option<QuoteView> {
    let entry = quotes.get(symbol)?;
    let quote = entry.get("quote").unwrap_or(entry);
    Some(QuoteView {
        symbol: symbol.to_owned(),
        last: number(quote, "/lastPrice").or_else(|| number(quote, "/mark")),
        bid: number(quote, "/bidPrice"),
        ask: number(quote, "/askPrice"),
        change: number(quote, "/netChange"),
        change_percent: number(quote, "/netPercentChange"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accounts_sum_positions_and_mask_the_number() {
        let view = account(
            "HASH",
            &json!({"securitiesAccount": {"accountNumber": "12345678",
            "currentBalances": {"liquidationValue": 1000.5, "cashAvailableForTrading": 200},
            "positions": [
                {"instrument": {"symbol": "AAPL"}, "longQuantity": 10, "shortQuantity": 0,
                 "currentDayProfitLoss": 5.004, "longOpenProfitLoss": 20},
                {"instrument": {"symbol": "MSFT"}, "longQuantity": 0, "shortQuantity": 2,
                 "currentDayProfitLoss": -1, "shortOpenProfitLoss": -3}
            ]}}),
        );
        assert_eq!(view.number, "…5678");
        assert_eq!(view.buying_power, Some(200.0));
        assert_eq!(view.day_pnl, Some(4.0));
        assert_eq!(view.open_pnl, Some(17.0));
        assert_eq!(view.positions[1].quantity, -2.0);
    }

    #[test]
    fn strategies_flatten_with_their_children() {
        let mut views = Vec::new();
        orders(
            "A",
            &json!({"orderId": 1, "status": "FILLED", "orderType": "LIMIT",
                "orderLegCollection": [{"instruction": "BUY", "quantity": 10,
                    "instrument": {"symbol": "AAPL"}}],
                "childOrderStrategies": [{"orderId": 2, "status": "WORKING",
                    "orderType": "STOP", "stopPrice": 150}]}),
            &mut views,
        );
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].legs, "BUY 10 AAPL");
        assert_eq!(views[0].leg_symbols, vec!["AAPL"]);
        assert!(!views[0].working);
        assert!(views[1].working);
        assert_eq!(views[1].stop_price, Some(150.0));
        assert!(!working("?"));
        assert!(!working("UNKNOWN"));
        assert!(working("WORKING"));
    }

    #[test]
    fn non_finite_numbers_are_rejected() {
        let q = quote(
            "AAPL",
            &json!({"AAPL": {"quote": {
                "lastPrice": "NaN",
                "bidPrice": "inf",
                "askPrice": "-inf",
                "netChange": "1.25"
            }}}),
        )
        .unwrap();
        assert_eq!(q.last, None);
        assert_eq!(q.bid, None);
        assert_eq!(q.ask, None);
        assert_eq!(q.change, Some(1.25));
    }

    #[test]
    fn child_order_strategies_stop_at_max_depth() {
        let mut node = json!({"orderId": 25, "status": "WORKING", "orderType": "LIMIT"});
        for id in (0..25).rev() {
            node = json!({
                "orderId": id,
                "status": "WORKING",
                "orderType": "LIMIT",
                "childOrderStrategies": [node],
            });
        }
        let mut views = Vec::new();
        orders("A", &node, &mut views);
        assert_eq!(views.len(), MAX_ORDER_DEPTH + 1);
        assert_eq!(views.first().unwrap().order_id, "0");
        assert_eq!(views.last().unwrap().order_id, MAX_ORDER_DEPTH.to_string());
    }

    #[test]
    fn accounts_mask_short_numbers_and_empty_numbers() {
        for short in ["1", "12", "123", "1234"] {
            let view = account(
                "SECRET_ACCOUNT_HASH_9999",
                &json!({"securitiesAccount": {"accountNumber": short}}),
            );
            assert_eq!(view.number, "****", "short={short}");
        }
        let empty = account(
            "SECRET_ACCOUNT_HASH_9999",
            &json!({"securitiesAccount": {}}),
        );
        assert_eq!(empty.number, "…9999");
    }
}
