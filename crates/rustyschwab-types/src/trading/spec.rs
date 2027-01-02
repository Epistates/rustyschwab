//! A compact JSON description of an order that expands to an
//! [`OrderRequest`] through the constructors, so JSON callers (the MCP
//! `build_order` tool, config files) get the same composition helpers as
//! Rust code without hand-nesting `childOrderStrategies`.

use super::{
    ComplexOrderStrategyType, OptionSymbol, OrderDuration, OrderInstruction, OrderRequest,
    OrderRequestInstrument, OrderRequestLeg, OrderSession, PositionEffect, PriceLinkBasis,
    PriceLinkType, RequestedDestination, SpecialInstruction, StopType, TaxLotMethod,
};
use crate::common::PutCall;
use crate::validation::{ValidationError, ValidationErrorKind as K};
use jiff::Timestamp;
use jiff::civil::Date;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// One order, keyed by `kind`. Single orders take a `leg` (or `legs` for
/// the net-priced multi-leg kinds) and optional `settings`; `oco`,
/// `trigger` and `bracket` nest other specs.
///
/// ```
/// use rustyschwab_types::trading::{OrderSpec, OrderStrategyType};
///
/// let spec: OrderSpec = serde_json::from_value(serde_json::json!({
///     "kind": "bracket",
///     "entry": {
///         "kind": "limit",
///         "leg": {"instruction": "BUY", "quantity": "10",
///                 "instrument": {"asset_type": "EQUITY", "symbol": "AAPL"}},
///         "price": "150.25",
///         "settings": {"tag": "swing-1"}
///     },
///     "take_profit": "160",
///     "stop_loss": "145"
/// }))
/// .unwrap();
/// let order = spec.build().unwrap();
/// assert_eq!(order.order_strategy_type, OrderStrategyType::Trigger);
/// assert_eq!(order.child_order_strategies[0].child_order_strategies.len(), 2);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
// The rustdoc example above is for Rust readers; the schema gets prose.
#[cfg_attr(
    feature = "schemars",
    schemars(
        description = "One order, keyed by `kind`. Single orders take a `leg` (or `legs` \
                            for the net-priced multi-leg kinds) and optional `settings`; `oco`, \
                            `trigger` and `bracket` nest other specs. Quantities and prices are \
                            decimal strings."
    )
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum OrderSpec {
    /// Fill at the market.
    Market {
        leg: LegSpec,
        #[serde(default)]
        settings: OrderSettings,
    },
    /// Fill at `price` or better.
    Limit {
        leg: LegSpec,
        #[serde(
            deserialize_with = "crate::common::exact_decimal::deserialize",
            serialize_with = "crate::common::exact_decimal::serialize_string"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
        price: Decimal,
        #[serde(default)]
        settings: OrderSettings,
    },
    /// Fill in the closing auction.
    MarketOnClose {
        leg: LegSpec,
        #[serde(default)]
        settings: OrderSettings,
    },
    /// Fill in the closing auction at `price` or better.
    LimitOnClose {
        leg: LegSpec,
        #[serde(
            deserialize_with = "crate::common::exact_decimal::deserialize",
            serialize_with = "crate::common::exact_decimal::serialize_string"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
        price: Decimal,
        #[serde(default)]
        settings: OrderSettings,
    },
    /// Become a market order once `stop_price` trades.
    Stop {
        leg: LegSpec,
        #[serde(
            deserialize_with = "crate::common::exact_decimal::deserialize",
            serialize_with = "crate::common::exact_decimal::serialize_string"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
        stop_price: Decimal,
        #[serde(default)]
        settings: OrderSettings,
    },
    /// Become a limit order at `price` once `stop_price` trades.
    StopLimit {
        leg: LegSpec,
        #[serde(
            deserialize_with = "crate::common::exact_decimal::deserialize",
            serialize_with = "crate::common::exact_decimal::serialize_string"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
        stop_price: Decimal,
        #[serde(
            deserialize_with = "crate::common::exact_decimal::deserialize",
            serialize_with = "crate::common::exact_decimal::serialize_string"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
        price: Decimal,
        #[serde(default)]
        settings: OrderSettings,
    },
    /// A stop that trails `basis` by `offset`, expressed as `link`.
    TrailingStop {
        leg: LegSpec,
        basis: PriceLinkBasis,
        link: PriceLinkType,
        #[serde(
            deserialize_with = "crate::common::exact_decimal::deserialize",
            serialize_with = "crate::common::exact_decimal::serialize_string"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
        offset: Decimal,
        #[serde(default)]
        settings: OrderSettings,
    },
    /// Multi-leg order paying at most `price` net.
    NetDebit {
        legs: Vec<LegSpec>,
        #[serde(
            deserialize_with = "crate::common::exact_decimal::deserialize",
            serialize_with = "crate::common::exact_decimal::serialize_string"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
        price: Decimal,
        #[serde(default)]
        settings: OrderSettings,
    },
    /// Multi-leg order collecting at least `price` net.
    NetCredit {
        legs: Vec<LegSpec>,
        #[serde(
            deserialize_with = "crate::common::exact_decimal::deserialize",
            serialize_with = "crate::common::exact_decimal::serialize_string"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
        price: Decimal,
        #[serde(default)]
        settings: OrderSettings,
    },
    /// Multi-leg order that must fill for zero net cost.
    NetZero {
        legs: Vec<LegSpec>,
        #[serde(default)]
        settings: OrderSettings,
    },
    /// Two orders; a fill on either cancels the other.
    Oco {
        first: Box<OrderSpec>,
        second: Box<OrderSpec>,
    },
    /// `children` are submitted once `entry` fills.
    Trigger {
        entry: Box<OrderSpec>,
        children: Vec<OrderSpec>,
    },
    /// `entry` triggers a good-till-cancel take-profit limit and stop-loss
    /// pair that close the entry leg; see [`OrderRequest::bracket`].
    Bracket {
        entry: Box<OrderSpec>,
        #[serde(
            deserialize_with = "crate::common::exact_decimal::deserialize",
            serialize_with = "crate::common::exact_decimal::serialize_string"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
        take_profit: Decimal,
        #[serde(
            deserialize_with = "crate::common::exact_decimal::deserialize",
            serialize_with = "crate::common::exact_decimal::serialize_string"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
        stop_loss: Decimal,
    },
}

/// One leg of an order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct LegSpec {
    pub instruction: OrderInstruction,
    /// Shares, or contracts for options.
    #[serde(
        deserialize_with = "crate::common::exact_decimal::deserialize",
        serialize_with = "crate::common::exact_decimal::serialize_string"
    )]
    #[cfg_attr(feature = "schemars", schemars(with = "crate::common::DecimalString"))]
    pub quantity: Decimal,
    pub instrument: InstrumentSpec,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_effect: Option<PositionEffect>,
}

/// What a leg trades, keyed by `asset_type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(
    tag = "asset_type",
    rename_all = "SCREAMING_SNAKE_CASE",
    deny_unknown_fields
)]
#[non_exhaustive]
pub enum InstrumentSpec {
    Equity {
        symbol: String,
    },
    /// Either an OSI `symbol` (`AAPL  240517P00190000`) or the contract by
    /// parts: `underlying`, `expiration` (`YYYY-MM-DD`), `right` (`PUT` /
    /// `CALL`) and `strike`.
    Option {
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        symbol: Option<String>,
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        underlying: Option<String>,
        #[serde(default)]
        #[cfg_attr(
            feature = "schemars",
            schemars(with = "Option<crate::common::jiff_schema::DateSchema>")
        )]
        #[serde(skip_serializing_if = "Option::is_none")]
        expiration: Option<Date>,
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        right: Option<PutCall>,
        #[serde(
            default,
            deserialize_with = "crate::common::exact_decimal::option::deserialize",
            serialize_with = "crate::common::exact_decimal::option::serialize_string"
        )]
        #[cfg_attr(
            feature = "schemars",
            schemars(with = "Option<crate::common::DecimalString>")
        )]
        #[serde(skip_serializing_if = "Option::is_none")]
        strike: Option<Decimal>,
    },
}

/// Fields every single order accepts. `session` defaults to `NORMAL` and
/// `duration` to `DAY`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields, default)]
pub struct OrderSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<OrderSession>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<OrderDuration>,
    /// Caller's own identifier for the order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complex_strategy: Option<ComplexOrderStrategyType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub special_instruction: Option<SpecialInstruction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<RequestedDestination>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tax_lot_method: Option<TaxLotMethod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_type: Option<StopType>,
    /// Hold the order until this RFC 3339 timestamp (`AWAITING_RELEASE_TIME`).
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "Option<crate::common::jiff_schema::TimestampSchema>")
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_time: Option<Timestamp>,
    /// Cancel the order at this RFC 3339 timestamp if it has not filled.
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "Option<crate::common::jiff_schema::TimestampSchema>")
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_time: Option<Timestamp>,
    #[serde(
        default,
        deserialize_with = "crate::common::exact_decimal::option::deserialize",
        serialize_with = "crate::common::exact_decimal::option::serialize_string"
    )]
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "Option<crate::common::DecimalString>")
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activation_price: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_link_basis: Option<PriceLinkBasis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_link_type: Option<PriceLinkType>,
}

impl OrderSettings {
    fn apply(self, mut order: OrderRequest) -> OrderRequest {
        if let Some(session) = self.session {
            order = order.with_session(session);
        }
        if let Some(duration) = self.duration {
            order = order.with_duration(duration);
        }
        if let Some(tag) = self.tag {
            order = order.with_tag(tag);
        }
        if let Some(strategy) = self.complex_strategy {
            order = order.with_complex_strategy(strategy);
        }
        if let Some(instruction) = self.special_instruction {
            order = order.with_special_instruction(instruction);
        }
        if let Some(destination) = self.destination {
            order = order.with_destination(destination);
        }
        if let Some(method) = self.tax_lot_method {
            order = order.with_tax_lot_method(method);
        }
        if let Some(stop_type) = self.stop_type {
            order = order.with_stop_type(stop_type);
        }
        if let Some(release_time) = self.release_time {
            order = order.with_release_time(release_time);
        }
        if let Some(cancel_time) = self.cancel_time {
            order = order.with_cancel_time(cancel_time);
        }
        if let Some(activation_price) = self.activation_price {
            order = order.with_activation_price(activation_price);
        }
        if let Some(basis) = self.price_link_basis {
            order.price_link_basis = Some(basis);
        }
        if let Some(link) = self.price_link_type {
            order.price_link_type = Some(link);
        }
        order
    }
}

impl InstrumentSpec {
    fn build(self) -> Result<OrderRequestInstrument, ValidationError> {
        match self {
            Self::Equity { symbol } => Ok(OrderRequestInstrument::equity(symbol)),
            Self::Option {
                symbol: Some(symbol),
                underlying: None,
                expiration: None,
                right: None,
                strike: None,
            } => {
                let parsed: OptionSymbol = symbol
                    .parse()
                    .map_err(|e: ValidationError| e.within("symbol"))?;
                Ok(OrderRequestInstrument::option(parsed))
            }
            Self::Option {
                symbol: None,
                underlying: Some(underlying),
                expiration: Some(expiration),
                right: Some(right),
                strike: Some(strike),
            } => Ok(OrderRequestInstrument::option(OptionSymbol::new(
                underlying, expiration, right, strike,
            )?)),
            Self::Option { .. } => Err(ValidationError::new(
                K::Structure,
                None,
                "An option instrument takes either an OSI symbol \
                 or all of underlying, expiration, right and strike",
            )),
        }
    }
}

impl LegSpec {
    fn build(self) -> Result<OrderRequestLeg, ValidationError> {
        let instrument = self
            .instrument
            .build()
            .map_err(|e| e.within("instrument"))?;
        let leg = OrderRequestLeg::new(self.instruction, instrument, self.quantity);
        Ok(match self.position_effect {
            Some(effect) => leg.with_position_effect(effect),
            None => leg,
        })
    }
}

fn build_leg(leg: LegSpec, index: usize) -> Result<OrderRequestLeg, ValidationError> {
    leg.build()
        .map_err(|e| e.within(&format!("orderLegCollection[{index}]")))
}

fn build_legs(legs: Vec<LegSpec>) -> Result<Vec<OrderRequestLeg>, ValidationError> {
    legs.into_iter()
        .enumerate()
        .map(|(i, leg)| build_leg(leg, i))
        .collect()
}

impl OrderSpec {
    /// Expand into a validated [`OrderRequest`]. A refusal names the field
    /// of the expanded request at fault, when there is one, as
    /// [`OrderRequest::validate`] does.
    pub fn build(self) -> Result<OrderRequest, ValidationError> {
        let order = self.expand()?;
        order.validate()?;
        Ok(order)
    }

    fn expand(self) -> Result<OrderRequest, ValidationError> {
        Ok(match self {
            Self::Market { leg, settings } => {
                settings.apply(OrderRequest::market(build_leg(leg, 0)?))
            }
            Self::Limit {
                leg,
                price,
                settings,
            } => settings.apply(OrderRequest::limit(build_leg(leg, 0)?, price)),
            Self::MarketOnClose { leg, settings } => {
                settings.apply(OrderRequest::market_on_close(build_leg(leg, 0)?))
            }
            Self::LimitOnClose {
                leg,
                price,
                settings,
            } => settings.apply(OrderRequest::limit_on_close(build_leg(leg, 0)?, price)),
            Self::Stop {
                leg,
                stop_price,
                settings,
            } => settings.apply(OrderRequest::stop(build_leg(leg, 0)?, stop_price)),
            Self::StopLimit {
                leg,
                stop_price,
                price,
                settings,
            } => settings.apply(OrderRequest::stop_limit(
                build_leg(leg, 0)?,
                stop_price,
                price,
            )),
            Self::TrailingStop {
                leg,
                basis,
                link,
                offset,
                settings,
            } => settings.apply(OrderRequest::trailing_stop(
                build_leg(leg, 0)?,
                basis,
                link,
                offset,
            )),
            Self::NetDebit {
                legs,
                price,
                settings,
            } => settings.apply(OrderRequest::net_debit(build_legs(legs)?, price)),
            Self::NetCredit {
                legs,
                price,
                settings,
            } => settings.apply(OrderRequest::net_credit(build_legs(legs)?, price)),
            Self::NetZero { legs, settings } => {
                settings.apply(OrderRequest::net_zero(build_legs(legs)?))
            }
            Self::Oco { first, second } => OrderRequest::one_cancels_other(
                first
                    .expand()
                    .map_err(|e| e.within("childOrderStrategies[0]"))?,
                second
                    .expand()
                    .map_err(|e| e.within("childOrderStrategies[1]"))?,
            ),
            Self::Trigger { entry, children } => {
                if matches!(*entry, Self::Oco { .. }) {
                    return Err(ValidationError::new(
                        K::Structure,
                        Some("orderStrategyType"),
                        "An OCO order cannot be the entry of a TRIGGER",
                    ));
                }
                if children.is_empty() {
                    return Err(ValidationError::new(
                        K::Missing,
                        Some("childOrderStrategies"),
                        "A trigger needs at least one child order",
                    ));
                }
                children.into_iter().enumerate().try_fold(
                    entry.expand()?,
                    |order, (j, child)| {
                        let expanded = child
                            .expand()
                            .map_err(|e| e.within(&format!("childOrderStrategies[{j}]")))?;
                        Ok::<_, ValidationError>(order.triggers(expanded))
                    },
                )?
            }
            Self::Bracket {
                entry,
                take_profit,
                stop_loss,
            } => entry.expand()?.bracket(take_profit, stop_loss)?,
        })
    }
}

impl TryFrom<OrderSpec> for OrderRequest {
    type Error = ValidationError;

    fn try_from(spec: OrderSpec) -> Result<Self, Self::Error> {
        spec.build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn build(spec: serde_json::Value) -> Result<serde_json::Value, String> {
        let spec: OrderSpec = serde_json::from_value(spec).map_err(|e| e.to_string())?;
        Ok(serde_json::to_value(spec.build().map_err(|e| e.to_string())?).unwrap())
    }

    #[test]
    fn a_refusal_names_the_field_of_the_expanded_request() {
        let spec: OrderSpec = serde_json::from_value(json!({"kind": "limit", "price": "0",
            "leg": {"instruction": "BUY", "quantity": "1",
                "instrument": {"asset_type": "EQUITY", "symbol": "AMD"}}}))
        .unwrap();
        let refused = spec.build().unwrap_err();
        assert_eq!(refused.field(), Some("price"), "{refused}");
        assert_eq!(refused.kind(), K::OutOfRange);
        let symbol: OrderSpec = serde_json::from_value(json!({"kind": "market",
            "leg": {"instruction": "BUY_TO_OPEN", "quantity": "1",
                "instrument": {"asset_type": "OPTION", "symbol": "AMD 1"}}}))
        .unwrap();
        assert_eq!(symbol.build().unwrap_err().kind(), K::Symbol);
    }

    #[test]
    fn specs_expand_to_the_documented_request_shapes() {
        let leg = json!({"instruction": "BUY", "quantity": "10",
            "instrument": {"asset_type": "EQUITY", "symbol": "AMD"}});
        assert_eq!(
            build(json!({"kind": "market", "leg": leg})).unwrap(),
            json!({
                "orderType": "MARKET", "session": "NORMAL", "duration": "DAY",
                "orderStrategyType": "SINGLE",
                "orderLegCollection": [{"instruction": "BUY", "quantity": 10,
                    "instrument": {"symbol": "AMD", "assetType": "EQUITY"}}]
            })
        );
        let bracket = build(json!({
            "kind": "bracket",
            "entry": {"kind": "limit", "leg": leg, "price": "150.25",
                      "settings": {"duration": "GOOD_TILL_CANCEL", "tag": "swing-1"}},
            "take_profit": "160",
            "stop_loss": "145"
        }))
        .unwrap();
        assert_eq!(bracket["orderStrategyType"], "TRIGGER");
        assert_eq!(bracket["duration"], "GOOD_TILL_CANCEL");
        assert_eq!(bracket["tag"], "swing-1");
        let exits = &bracket["childOrderStrategies"][0];
        assert_eq!(exits["orderStrategyType"], "OCO");
        assert_eq!(exits["childOrderStrategies"][0]["price"], "160");
        assert_eq!(exits["childOrderStrategies"][1]["stopPrice"], "145");
        assert_eq!(
            exits["childOrderStrategies"][1]["orderLegCollection"][0]["instruction"],
            "SELL"
        );
        let sell = json!({"instruction": "SELL", "quantity": "2",
            "instrument": {"asset_type": "EQUITY", "symbol": "XYZ"}});
        let trigger = build(json!({
            "kind": "trigger",
            "entry": {"kind": "limit", "leg": leg, "price": "14.97"},
            "children": [{
                "kind": "oco",
                "first": {"kind": "limit", "leg": sell, "price": "15.27"},
                "second": {"kind": "stop_limit", "leg": sell, "stop_price": "11.30",
                           "price": "11.27"}
            }]
        }))
        .unwrap();
        assert_eq!(trigger["orderStrategyType"], "TRIGGER");
        assert_eq!(
            trigger["childOrderStrategies"][0]["childOrderStrategies"][1]["orderType"],
            "STOP_LIMIT"
        );
        let trailing = build(json!({
            "kind": "trailing_stop", "leg": sell, "basis": "BID", "link": "VALUE",
            "offset": "10", "settings": {"stop_type": "MARK", "destination": "AUTO"}
        }))
        .unwrap();
        assert_eq!(trailing["stopPriceLinkBasis"], "BID");
        assert_eq!(trailing["stopPriceOffset"], "10");
        assert_eq!(trailing["stopType"], "MARK");
        assert_eq!(trailing["requestedDestination"], "AUTO");
    }

    #[test]
    fn option_instruments_accept_osi_symbols_or_contract_parts() {
        let by_parts = json!({"asset_type": "OPTION", "underlying": "aapl",
            "expiration": "2024-05-17", "right": "PUT", "strike": "190"});
        let by_symbol = json!({"asset_type": "OPTION", "symbol": "AAPL  240517P00190000"});
        for instrument in [by_parts, by_symbol] {
            let order = build(json!({
                "kind": "net_credit",
                "legs": [
                    {"instruction": "SELL_TO_OPEN", "quantity": "1", "instrument": instrument,
                     "position_effect": "OPENING"},
                    {"instruction": "BUY_TO_OPEN", "quantity": "1",
                     "instrument": {"asset_type": "OPTION", "symbol": "AAPL  240517P00185000"}}
                ],
                "price": "1.05",
                "settings": {"complex_strategy": "VERTICAL"}
            }))
            .unwrap();
            assert_eq!(order["orderType"], "NET_CREDIT");
            assert_eq!(order["complexOrderStrategyType"], "VERTICAL");
            let leg = &order["orderLegCollection"][0];
            assert_eq!(leg["instrument"]["symbol"], "AAPL  240517P00190000");
            assert_eq!(leg["instrument"]["assetType"], "OPTION");
            assert_eq!(leg["positionEffect"], "OPENING");
        }
    }

    #[test]
    fn malformed_specs_are_rejected() {
        let leg = json!({"instruction": "BUY", "quantity": "1",
            "instrument": {"asset_type": "EQUITY", "symbol": "AMD"}});
        // Unknown keys and unknown kinds fail deserialization.
        assert!(
            build(json!({"kind": "limit", "leg": leg, "price": "1", "duration": "DAY"})).is_err()
        );
        assert!(
            build(json!({"kind": "limit", "leg": leg, "price": "1",
            "settings": {"durration": "DAY"}}))
            .is_err()
        );
        assert!(build(json!({"kind": "iceberg", "leg": leg})).is_err());
        assert!(build(json!({"kind": "limit", "leg": leg})).is_err());
        // Options need exactly one description.
        for instrument in [
            json!({"asset_type": "OPTION"}),
            json!({"asset_type": "OPTION", "symbol": "AAPL  240517P00190000", "strike": "190"}),
            json!({"asset_type": "OPTION", "underlying": "AAPL", "strike": "190"}),
            json!({"asset_type": "OPTION", "symbol": "AAPL"}),
            json!({"asset_type": "FUTURE", "symbol": "/ES"}),
        ] {
            assert!(
                build(
                    json!({"kind": "market", "leg": {"instruction": "BUY_TO_OPEN",
                    "quantity": "1", "instrument": instrument}})
                )
                .is_err(),
                "{instrument}"
            );
        }
        // Structural rules from the constructors and validate() apply.
        assert!(
            build(
                json!({"kind": "trigger", "entry": {"kind": "market", "leg": leg},
            "children": []})
            )
            .is_err()
        );
        assert!(
            build(
                json!({"kind": "bracket", "entry": {"kind": "market", "leg": leg},
            "take_profit": "1", "stop_loss": "2"})
            )
            .is_err()
        );
        assert!(build(json!({"kind": "limit", "leg": leg, "price": "0"})).is_err());
    }

    #[test]
    fn specs_round_trip_through_serde() {
        let spec = OrderSpec::Bracket {
            entry: Box::new(OrderSpec::Limit {
                leg: LegSpec {
                    instruction: OrderInstruction::Buy,
                    quantity: Decimal::from(10),
                    instrument: InstrumentSpec::Equity {
                        symbol: "AAPL".into(),
                    },
                    position_effect: None,
                },
                price: Decimal::new(15025, 2),
                settings: OrderSettings {
                    duration: Some(OrderDuration::Gtc),
                    ..OrderSettings::default()
                },
            }),
            take_profit: Decimal::from(160),
            stop_loss: Decimal::from(145),
        };
        let json = serde_json::to_value(&spec).unwrap();
        assert_eq!(json["kind"], "bracket");
        assert_eq!(json["entry"]["kind"], "limit");
        assert_eq!(json["entry"]["price"], "150.25");
        assert_eq!(json["entry"]["leg"]["quantity"], "10");
        assert_eq!(json["take_profit"], "160");
        assert_eq!(json["stop_loss"], "145");
        assert_eq!(json["entry"]["settings"]["duration"], "GOOD_TILL_CANCEL");
        assert_eq!(serde_json::from_value::<OrderSpec>(json).unwrap(), spec);
    }

    #[test]
    fn on_close_orders_and_schedule_settings_expand_and_validate() {
        let leg = json!({"instruction": "BUY", "quantity": "5",
            "instrument": {"asset_type": "EQUITY", "symbol": "MSFT"}});
        let moc = build(json!({"kind": "market_on_close", "leg": leg})).unwrap();
        assert_eq!(moc["orderType"], "MARKET_ON_CLOSE");
        assert_eq!(moc["session"], "NORMAL");
        assert_eq!(moc["duration"], "DAY");

        let loc = build(json!({
            "kind": "limit_on_close",
            "leg": leg,
            "price": "410.50",
            "settings": {
                "release_time": "2026-01-05T19:00:00Z",
                "cancel_time": "2026-01-05T20:00:00Z",
                "activation_price": "409.00"
            }
        }))
        .unwrap();
        assert_eq!(loc["orderType"], "LIMIT_ON_CLOSE");
        assert_eq!(loc["price"], "410.50");
        assert_eq!(loc["releaseTime"], "2026-01-05T19:00:00.000Z");
        assert_eq!(loc["cancelTime"], "2026-01-05T20:00:00.000Z");
        assert_eq!(loc["activationPrice"], "409.00");

        assert!(
            build(json!({
                "kind": "limit_on_close",
                "leg": leg,
                "price": "410.50",
                "settings": {"duration": "GOOD_TILL_CANCEL"}
            }))
            .is_err()
        );
        assert!(
            build(json!({
                "kind": "limit",
                "leg": leg,
                "price": "410.50",
                "settings": {"price_link_basis": "BID"}
            }))
            .is_err()
        );
    }

    #[test]
    fn expand_attaches_paths_and_rejects_oco_trigger_entry() {
        let bad_opt = json!({"instruction": "BUY_TO_OPEN", "quantity": "1",
            "instrument": {"asset_type": "OPTION", "symbol": "BAD"}});
        let good_opt = json!({"instruction": "SELL_TO_OPEN", "quantity": "1",
            "instrument": {"asset_type": "OPTION", "symbol": "AAPL  240517P00190000"}});
        let spec: OrderSpec = serde_json::from_value(json!({
            "kind": "net_debit",
            "price": "1.00",
            "legs": [good_opt, bad_opt]
        }))
        .unwrap();
        let err = spec.build().unwrap_err();
        assert_eq!(err.kind(), K::Symbol);
        assert_eq!(err.field(), Some("orderLegCollection[1].instrument.symbol"));

        let eq = json!({"instruction": "BUY", "quantity": "1",
            "instrument": {"asset_type": "EQUITY", "symbol": "AAPL"}});
        let nested: OrderSpec = serde_json::from_value(json!({
            "kind": "trigger",
            "entry": {"kind": "market", "leg": eq},
            "children": [
                {"kind": "market", "leg": eq},
                {"kind": "market", "leg": bad_opt}
            ]
        }))
        .unwrap();
        let err = nested.build().unwrap_err();
        assert_eq!(err.kind(), K::Symbol);
        assert_eq!(
            err.field(),
            Some("childOrderStrategies[1].orderLegCollection[0].instrument.symbol")
        );

        let oco_entry: OrderSpec = serde_json::from_value(json!({
            "kind": "trigger",
            "entry": {
                "kind": "oco",
                "first": {"kind": "limit", "leg": eq, "price": "10"},
                "second": {"kind": "limit", "leg": eq, "price": "11"}
            },
            "children": [{"kind": "market", "leg": eq}]
        }))
        .unwrap();
        let err = oco_entry.build().unwrap_err();
        assert_eq!(err.kind(), K::Structure);
        assert_eq!(err.field(), Some("orderStrategyType"));
    }
}
