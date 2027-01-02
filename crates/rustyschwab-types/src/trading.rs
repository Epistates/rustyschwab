//! Trading types including orders, transactions, and execution reports.
//!
//! This module contains types for trading operations:
//!
//! - Order creation and management
//! - Order status and responses
//! - Transaction history
//! - Execution reports
//! - Query parameters for the order and transaction listings
//!   ([`OrdersParams`],
//!   [`TransactionsParams`])
//!
//! # Building orders
//!
//! [`OrderRequest`] is the strict outbound
//! shape. Its constructors assemble it the way Schwab's order examples are
//! written, so callers never hand-nest `childOrderStrategies`: single orders
//! start from a leg
//! ([`OrderRequestLeg::equity`](crate::trading::OrderRequestLeg::equity),
//! [`OrderRequestLeg::option`](crate::trading::OrderRequestLeg::option)) and
//! an order type ([`OrderRequest::market`](crate::trading::OrderRequest::market),
//! [`OrderRequest::limit`](crate::trading::OrderRequest::limit), …), default
//! to the `NORMAL` session and `DAY` duration, and take `with_*` setters;
//! [`OrderRequest::one_cancels_other`](crate::trading::OrderRequest::one_cancels_other),
//! [`OrderRequest::triggers`](crate::trading::OrderRequest::triggers) and
//! [`OrderRequest::bracket`](crate::trading::OrderRequest::bracket) compose
//! them. [`OptionSymbol`] formats and parses
//! OSI option symbols.
//! [`OrderRequest::validate`](crate::trading::OrderRequest::validate) checks
//! structure before submission.
//!
//! ```
//! use rustyschwab_types::Decimal;
//! use rustyschwab_types::trading::{OrderDuration, OrderInstruction, OrderRequest, OrderRequestLeg};
//!
//! let entry = OrderRequest::limit(
//!     OrderRequestLeg::equity(OrderInstruction::Buy, "AAPL", 10),
//!     Decimal::new(15025, 2),
//! )
//! .with_duration(OrderDuration::Gtc)
//! .with_tag("swing-1");
//! // Buy at 150.25; once filled, sell at 160 or stop out at 145.
//! let bracket = entry.bracket(Decimal::from(160), Decimal::from(145)).unwrap();
//! bracket.validate().unwrap();
//! ```

use crate::common::{AccountsInstrument, AssetType, PutCall};
use crate::validation::{ValidationError, ValidationError as VE, ValidationErrorKind as K};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

mod builder;
mod payoff;
mod spec;
pub use builder::OptionSymbol;
pub use payoff::{DefinedRisk, defined_risk};
pub use spec::{InstrumentSpec, LegSpec, OrderSettings, OrderSpec};

/// An order as Schwab reports it. Tolerant: every enum decodes a value this
/// release does not know as `Unknown` (see [`Wire`](crate::common::Wire)),
/// and undocumented fields land in `extra`. Times are the broker's ISO-8601
/// strings, kept verbatim.
///
/// `session`, `duration` and `order_type` are `None` when Schwab omits
/// them, as it does on an `OCO` parent: nothing is inferred.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Order {
    #[serde(default, deserialize_with = "crate::common::optional_id")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<OrderSession>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<OrderDuration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_type: Option<OrderType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complex_order_strategy_type: Option<ComplexOrderStrategyType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filled_quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_destination: Option<RequestedDestination>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination_link_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    #[serde(default)]
    pub order_leg_collection: Vec<OrderLeg>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_strategy_type: Option<OrderStrategyType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<OrderStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entered_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_price_link_basis: Option<PriceLinkBasis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_price_link_type: Option<PriceLinkType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_price_offset: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_type: Option<StopType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_link_basis: Option<PriceLinkBasis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_link_type: Option<PriceLinkType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activation_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tax_lot_method: Option<TaxLotMethod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub special_instruction: Option<SpecialInstruction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default)]
    pub child_order_strategies: Vec<Order>,
    #[serde(default)]
    pub replacing_order_collection: Vec<Order>,
    #[serde(default)]
    pub order_activity_collection: Vec<OrderActivity>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
    #[serde(default, deserialize_with = "crate::common::optional_id")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_number: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
// One leg Schwab sends without a field must not fail the whole order list.
#[serde(rename_all = "camelCase", default)]
#[non_exhaustive]
pub struct OrderLeg {
    pub order_leg_type: OrderLegType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<i64>,
    pub instrument: AccountsInstrument,
    pub instruction: OrderInstruction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_effect: Option<PositionEffect>,
    pub quantity: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity_type: Option<QuantityType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_cap_gains: Option<DivCapGains>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_symbol: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// One entry of `orderActivityCollection`: an execution (partial or full
/// fill) or an order action. The real payload carries more than the spec
/// documents (an `activityId`, `executionType: CANCELED`), so
/// `execution_type` stays a string and the rest lands in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct OrderActivity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_type: Option<OrderActivityType>,
    /// `FILL` is the only documented value; `CANCELED` has been observed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_remaining_quantity: Option<f64>,
    #[serde(default)]
    pub execution_legs: Vec<ExecutionLeg>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum OrderActivityType {
    Execution,
    OrderAction,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// Per-leg detail of an [`OrderActivity`] execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ExecutionLeg {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leg_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mismarked_quantity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// How an order leg's `quantity` is denominated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum QuantityType {
    AllShares,
    Dollars,
    Shares,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum OrderSession {
    #[default]
    Normal,
    Am,
    Pm,
    Seamless,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum OrderDuration {
    #[default]
    Day,
    #[serde(rename = "GOOD_TILL_CANCEL")]
    Gtc,
    FillOrKill,
    ImmediateOrCancel,
    EndOfWeek,
    EndOfMonth,
    NextEndOfMonth,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// `CABINET`, `NON_MARKETABLE` and `EXERCISE` appear on orders Schwab
/// reports back but cannot be submitted, so the request schema leaves them
/// out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum OrderType {
    Market,
    Limit,
    Stop,
    StopLimit,
    TrailingStop,
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Cabinet,
    #[cfg_attr(feature = "schemars", schemars(skip))]
    NonMarketable,
    MarketOnClose,
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Exercise,
    TrailingStopLimit,
    NetDebit,
    NetCredit,
    NetZero,
    LimitOnClose,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum ComplexOrderStrategyType {
    None,
    Covered,
    Vertical,
    BackRatio,
    Calendar,
    Diagonal,
    Straddle,
    Strangle,
    CollarSynthetic,
    Butterfly,
    Condor,
    IronCondor,
    VerticalRoll,
    CollarWithStock,
    DoubleDiagonal,
    UnbalancedButterfly,
    UnbalancedCondor,
    UnbalancedIronCondor,
    UnbalancedVerticalRoll,
    MutualFundSwap,
    Custom,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// Only [`Single`](Self::Single), [`Oco`](Self::Oco), and
/// [`Trigger`](Self::Trigger) can be submitted; the rest appear on orders
/// Schwab reports back, and are left out of the request schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum OrderStrategyType {
    #[default]
    Single,
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Cancel,
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Recall,
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Pair,
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Flatten,
    #[cfg_attr(feature = "schemars", schemars(skip))]
    TwoDaySwap,
    #[cfg_attr(feature = "schemars", schemars(skip))]
    BlastAll,
    Oco,
    Trigger,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum OrderStatus {
    AwaitingParentOrder,
    AwaitingCondition,
    AwaitingStopCondition,
    AwaitingManualReview,
    Accepted,
    AwaitingUrOut,
    PendingActivation,
    Queued,
    Working,
    Rejected,
    PendingCancel,
    Canceled,
    PendingReplace,
    Replaced,
    Filled,
    Expired,
    New,
    AwaitingReleaseTime,
    PendingAcknowledgement,
    PendingRecall,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

impl OrderStatus {
    /// Canonical Schwab API names for statuses where an order may still change
    /// or fill (`is_working() == true`). Excludes `UNKNOWN`.
    pub const OPEN_API_NAMES: &'static [&'static str] = &[
        "AWAITING_PARENT_ORDER",
        "AWAITING_CONDITION",
        "AWAITING_STOP_CONDITION",
        "AWAITING_MANUAL_REVIEW",
        "ACCEPTED",
        "AWAITING_UR_OUT",
        "PENDING_ACTIVATION",
        "QUEUED",
        "WORKING",
        "PENDING_CANCEL",
        "PENDING_REPLACE",
        "NEW",
        "AWAITING_RELEASE_TIME",
        "PENDING_ACKNOWLEDGEMENT",
        "PENDING_RECALL",
    ];

    /// Schwab will not change the order again: it filled, was canceled,
    /// rejected, expired or replaced. Every other status, including one
    /// this crate does not know, may still fill.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Filled | Self::Canceled | Self::Rejected | Self::Expired | Self::Replaced
        )
    }

    /// Known statuses where the order is still active at Schwab. Excludes
    /// [`Self::Unknown`] so unrecognized values do not masquerade as known
    /// working orders; use [`Self::is_terminal`] for fail-closed ambiguity checks.
    pub const fn is_working(self) -> bool {
        !self.is_terminal() && !matches!(self, Self::Unknown)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum OrderLegType {
    Equity,
    Option,
    Index,
    MutualFund,
    CashEquivalent,
    FixedIncome,
    Currency,
    CollectiveInvestment,
    #[default]
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum OrderInstruction {
    Buy,
    Sell,
    BuyToCover,
    SellShort,
    BuyToOpen,
    BuyToClose,
    SellToOpen,
    SellToClose,
    Exchange,
    SellShortExempt,
    #[default]
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum PositionEffect {
    Opening,
    Closing,
    #[default]
    Automatic,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// What a linked (trailing) price follows: `priceLinkBasis` and
/// `stopPriceLinkBasis`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum PriceLinkBasis {
    Manual,
    Base,
    Trigger,
    Last,
    Bid,
    Ask,
    AskBid,
    Mark,
    Average,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// How a linked price's offset is expressed: `priceLinkType` and
/// `stopPriceLinkType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum PriceLinkType {
    Value,
    Percent,
    Tick,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// Which price a stop order triggers on (`stopType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum StopType {
    Standard,
    Bid,
    Ask,
    Last,
    Mark,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum TaxLotMethod {
    Fifo,
    Lifo,
    HighCost,
    LowCost,
    AverageCost,
    SpecificLot,
    LossHarvester,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum SpecialInstruction {
    AllOrNone,
    DoNotReduce,
    AllOrNoneDoNotReduce,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// Routing venue for `requestedDestination`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum RequestedDestination {
    Inet,
    EcnArca,
    Cboe,
    Amex,
    Phlx,
    Ise,
    Box,
    Nyse,
    Nasdaq,
    Bats,
    C2,
    Auto,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// The answer to `POST .../previewOrder`: Schwab's verdict on an order
/// without placing it.
///
/// A preview Schwab would refuse still answers 200; read
/// [`is_rejected`](Self::is_rejected) (and the `rejects`) rather than the
/// HTTP status. Fields Schwab adds land in `extra`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", default)]
#[non_exhaustive]
pub struct OrderPreview {
    #[serde(deserialize_with = "crate::common::optional_id")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_strategy: Option<PreviewOrderStrategy>,
    pub order_validation_result: OrderValidationResult,
    /// Commission and fee legs, as Schwab reports them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commission_and_fee: Option<serde_json::Value>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl OrderPreview {
    /// Whether Schwab would refuse the order: a `reject` finding, or the
    /// previewed strategy's status `REJECTED`.
    pub fn is_rejected(&self) -> bool {
        !self.order_validation_result.rejects.is_empty()
            || self
                .order_strategy
                .as_ref()
                .is_some_and(|s| s.status == Some(OrderStatus::Rejected))
    }
    /// The reasons Schwab gave for refusing it.
    pub fn rejection_reasons(&self) -> Vec<&str> {
        self.order_validation_result
            .rejects
            .iter()
            .filter_map(ValidationFinding::text)
            .collect()
    }
}

/// The order as Schwab previewed it: its status and projected balances;
/// the rest of the strategy is in `extra`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", default)]
#[non_exhaustive]
pub struct PreviewOrderStrategy {
    #[serde(deserialize_with = "crate::common::lenient")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<OrderStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_balance: Option<PreviewOrderBalance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_value: Option<f64>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// What the order would do to the account's balances.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", default)]
#[non_exhaustive]
pub struct PreviewOrderBalance {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_available_fund: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_buying_power: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_commission: Option<f64>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Schwab's validation findings, by severity.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", default)]
#[non_exhaustive]
pub struct OrderValidationResult {
    pub alerts: Vec<ValidationFinding>,
    pub accepts: Vec<ValidationFinding>,
    pub rejects: Vec<ValidationFinding>,
    pub reviews: Vec<ValidationFinding>,
    pub warns: Vec<ValidationFinding>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// One validation finding on a preview.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", default)]
#[non_exhaustive]
pub struct ValidationFinding {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation_rule_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_severity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub override_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub override_severity: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl ValidationFinding {
    /// The finding's text: `activityMessage`, else `message`.
    pub fn text(&self) -> Option<&str> {
        self.activity_message.as_deref().or(self.message.as_deref())
    }
}

/// Result of submitting an order via `POST .../orders` or `PUT .../orders/{id}`.
///
/// Schwab returns **201 Created with an empty body**; the only payload is a
/// `Location` header pointing at the new order resource. The order ID is the
/// last path segment of that URL. If the order filled immediately, Schwab may
/// omit the header entirely — hence both fields are optional.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct OrderSubmitResponse {
    /// Order ID parsed from the `Location` header's last path segment;
    /// `None` when that segment is not a whole number that fits in a `u64`,
    /// written in plain digits.
    pub order_id: Option<String>,
    /// Full `Location` header value, when present.
    pub location: Option<String>,
}

/// Query parameters for `GET .../orders` (one account) and `GET /orders`
/// (every linked account).
///
/// Both bounds are required by Schwab, which formats them as
/// [`schwab_timestamp`](crate::common::schwab_timestamp) on the wire and
/// lists only orders entered in the last 60 days, however far back the
/// window reaches. Callers that want the whole horizon should stay just
/// inside it; the SDK's own reads use 59 days.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct OrdersParams {
    /// No orders entered before this instant are returned.
    #[serde(serialize_with = "crate::common::serialize_timestamp")]
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "crate::common::jiff_schema::TimestampSchema")
    )]
    pub from_entered_time: Timestamp,
    /// No orders entered after this instant are returned.
    #[serde(serialize_with = "crate::common::serialize_timestamp")]
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "crate::common::jiff_schema::TimestampSchema")
    )]
    pub to_entered_time: Timestamp,
    /// Page size (≥ 1); Schwab's default is 3000.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_results: Option<u32>,
    /// Only orders in this status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<OrderStatus>,
}

impl OrdersParams {
    /// Every order entered in the window, in Schwab's default page size.
    pub fn new(from_entered_time: Timestamp, to_entered_time: Timestamp) -> Self {
        Self {
            from_entered_time,
            to_entered_time,
            max_results: None,
            status: None,
        }
    }

    /// Check the request against Schwab's documented bounds.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.from_entered_time > self.to_entered_time {
            return Err(VE::new(
                K::OutOfRange,
                Some("fromEnteredTime"),
                "fromEnteredTime must not be after toEnteredTime",
            ));
        }
        if self.max_results == Some(0) {
            return Err(VE::new(
                K::OutOfRange,
                Some("maxResults"),
                "maxResults must be at least 1",
            ));
        }
        crate::common::known("status", self.status.as_ref())
    }
}

/// A transaction as Schwab reports it: header fields plus one
/// [`TransferItem`] per instrument moved and per fee charged. There is no
/// top-level instrument or fee map; a trade's security leg and each of its
/// fees are separate items, and the fees are the ones whose
/// [`fee_type`](TransferItem::fee_type) is set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Transaction {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<TransactionUser>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "crate::common::optional_id")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_number: Option<String>,
    /// `Unknown` for a category this release does not know.
    #[serde(rename = "type")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_: Option<TransactionType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<TransactionStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_account: Option<SubAccount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settlement_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_id: Option<i64>,
    #[serde(default, deserialize_with = "crate::common::optional_id")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_amount: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_type: Option<TransactionActivityType>,
    #[serde(default)]
    pub transfer_items: Vec<TransferItem>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Transaction category; the `type` of a [`Transaction`] and the value set
/// of the `types` filter on `GET .../transactions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum TransactionType {
    Trade,
    ReceiveAndDeliver,
    DividendOrInterest,
    AchReceipt,
    AchDisbursement,
    CashReceipt,
    CashDisbursement,
    ElectronicFund,
    WireOut,
    WireIn,
    Journal,
    Memorandum,
    MarginCall,
    MoneyMarket,
    SmaAdjustment,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

impl TransactionType {
    /// Wire name used in the `types` query parameter.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trade => "TRADE",
            Self::ReceiveAndDeliver => "RECEIVE_AND_DELIVER",
            Self::DividendOrInterest => "DIVIDEND_OR_INTEREST",
            Self::AchReceipt => "ACH_RECEIPT",
            Self::AchDisbursement => "ACH_DISBURSEMENT",
            Self::CashReceipt => "CASH_RECEIPT",
            Self::CashDisbursement => "CASH_DISBURSEMENT",
            Self::ElectronicFund => "ELECTRONIC_FUND",
            Self::WireOut => "WIRE_OUT",
            Self::WireIn => "WIRE_IN",
            Self::Journal => "JOURNAL",
            Self::Memorandum => "MEMORANDUM",
            Self::MarginCall => "MARGIN_CALL",
            Self::MoneyMarket => "MONEY_MARKET",
            Self::SmaAdjustment => "SMA_ADJUSTMENT",
            Self::Unknown => "UNKNOWN",
        }
    }
}

impl std::fmt::Display for TransactionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum TransactionStatus {
    Valid,
    Invalid,
    Pending,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// Ledger a transaction settled against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum SubAccount {
    Cash,
    Margin,
    Short,
    Div,
    Income,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum TransactionActivityType {
    ActivityCorrection,
    Execution,
    OrderAction,
    Transfer,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// One leg of a [`Transaction`]: a security or cash movement, or a fee.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct TransferItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument: Option<TransactionInstrument>,
    /// Quantity moved (shares, contracts, or currency units).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    /// Set on fee items only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_type: Option<FeeType>,
    /// `Unknown` when Schwab reports `UNKNOWN`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_effect: Option<PositionEffect>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum FeeType {
    Commission,
    SecFee,
    StrFee,
    RFee,
    CdscFee,
    OptRegFee,
    AdditionalFee,
    MiscellaneousFee,
    Ftt,
    FuturesClearingFee,
    FuturesDeskOfficeFee,
    FuturesExchangeFee,
    FuturesGlobexFee,
    FuturesNfaFee,
    FuturesPitBrokerageFee,
    FuturesTransactionFee,
    LowProceedsCommission,
    BaseCharge,
    GeneralCharge,
    GstFee,
    TafFee,
    IndexOptionFee,
    TefraTax,
    StateTax,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct TransactionUser {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cd_domain_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(rename = "type")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_user_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_rep_code: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// The instrument on a [`TransferItem`] (`TransactionInstrument` in the
/// Trader API spec). The base fields plus the option, fixed-income and
/// future extensions are typed; the rest lands in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", default)]
#[non_exhaustive]
pub struct TransactionInstrument {
    pub asset_type: AssetType,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cusip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instrument_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_change: Option<f64>,
    /// Subtype whose value set depends on `asset_type` (`COMMON_STOCK`,
    /// `SWEEP_VEHICLE`, `VANILLA`, …).
    #[serde(rename = "type")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,
    /// Observed on live payloads (`ACTIVE`), undocumented in the spec.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Observed on live payloads, undocumented in the spec.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closing_price: Option<f64>,
    /// Options and futures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiration_date: Option<String>,
    /// Options only. `None` when Schwab reports `UNKNOWN`.
    #[serde(default, deserialize_with = "crate::common::lenient")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub put_call: Option<PutCall>,
    /// Options only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strike_price: Option<f64>,
    /// Options only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_premium_multiplier: Option<i64>,
    /// Options only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_symbol: Option<String>,
    /// Options only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_cusip: Option<String>,
    /// Fixed income only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maturity_date: Option<String>,
    /// Fixed income only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub factor: Option<f64>,
    /// Fixed income only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_rate: Option<f64>,
    /// Fixed income and futures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Query parameters for `GET .../transactions`.
///
/// Both bounds and at least one type are required by Schwab, which formats
/// the bounds as [`schwab_timestamp`](crate::common::schwab_timestamp) on
/// the wire, joins the types with commas, and caps the window at one year.
/// Transaction history reaches back that far; the order list
/// ([`OrdersParams`]) reaches back only 60 days. The two limits are
/// different, and neither is enforced here: Schwab answers the request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TransactionsParams {
    /// No transactions before this instant are returned.
    #[serde(serialize_with = "crate::common::serialize_timestamp")]
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "crate::common::jiff_schema::TimestampSchema")
    )]
    pub start_date: Timestamp,
    /// No transactions after this instant are returned.
    #[serde(serialize_with = "crate::common::serialize_timestamp")]
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "crate::common::jiff_schema::TimestampSchema")
    )]
    pub end_date: Timestamp,
    /// Transaction categories to include (at least one). Serializes as the
    /// comma-joined list the query string takes; deserializes from that or
    /// from a JSON array.
    #[serde(
        serialize_with = "serialize_transaction_types",
        deserialize_with = "deserialize_transaction_types"
    )]
    pub types: Vec<TransactionType>,
    /// Only activity in this symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
}

impl TransactionsParams {
    /// Every transaction of the given types in the window.
    pub fn new(
        start_date: Timestamp,
        end_date: Timestamp,
        types: impl IntoIterator<Item = TransactionType>,
    ) -> Self {
        Self {
            start_date,
            end_date,
            types: types.into_iter().collect(),
            symbol: None,
        }
    }

    /// Check the request against Schwab's documented bounds.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.start_date > self.end_date {
            return Err(VE::new(
                K::OutOfRange,
                Some("startDate"),
                "startDate must not be after endDate",
            ));
        }
        if self.types.is_empty() {
            return Err(VE::new(
                K::Missing,
                Some("types"),
                "types must name at least one transaction type",
            ));
        }
        for t in &self.types {
            crate::common::known("types", Some(t))?;
        }
        if self.symbol.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err(VE::new(
                K::Symbol,
                Some("symbol"),
                "symbol must not be blank",
            ));
        }
        Ok(())
    }
}

/// Comma-joined wire names, the only list encoding the query string takes.
fn serialize_transaction_types<S: serde::Serializer>(
    types: &[TransactionType],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let csv = types
        .iter()
        .map(|t| t.as_str())
        .collect::<Vec<_>>()
        .join(",");
    serializer.serialize_str(&csv)
}

/// Accept the comma-joined wire form back, so serialized params round-trip.
fn deserialize_transaction_types<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<TransactionType>, D::Error> {
    use serde::de::IntoDeserializer;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Types {
        List(Vec<TransactionType>),
        Csv(String),
    }

    match Types::deserialize(deserializer)? {
        Types::List(types) => Ok(types),
        Types::Csv(csv) if csv.trim().is_empty() => Ok(Vec::new()),
        Types::Csv(csv) => csv
            .split(',')
            .map(|name| TransactionType::deserialize(name.trim().into_deserializer()))
            .collect(),
    }
}

/// Outgoing orders have a strict schema, separate from tolerant broker responses.
/// Unsupported fields fail deserialization rather than silently altering a trade,
/// and decimals parse exactly (see [`exact_decimal`](crate::common::exact_decimal)).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OrderRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<OrderSession>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<OrderDuration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_type: Option<OrderType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complex_order_strategy_type: Option<ComplexOrderStrategyType>,
    /// The order's unit count, when present: a single leg trades exactly it,
    /// and each leg of a multi-leg order a whole multiple of it (a 1x2
    /// ratio of 5 has legs of 5 and 10). Sent as a JSON number.
    #[serde(
        default,
        deserialize_with = "crate::common::exact_decimal::option::deserialize",
        serialize_with = "crate::common::exact_decimal::option::serialize_number"
    )]
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "Option<crate::common::QuantityNumber>")
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<rust_decimal::Decimal>,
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
    pub price: Option<rust_decimal::Decimal>,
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
    pub stop_price: Option<rust_decimal::Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_price_link_basis: Option<PriceLinkBasis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_price_link_type: Option<PriceLinkType>,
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
    pub stop_price_offset: Option<rust_decimal::Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_type: Option<StopType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_link_basis: Option<PriceLinkBasis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_link_type: Option<PriceLinkType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tax_lot_method: Option<TaxLotMethod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub special_instruction: Option<SpecialInstruction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_destination: Option<RequestedDestination>,
    /// Hold the order until this time (Schwab reports it
    /// `AWAITING_RELEASE_TIME` until then).
    #[serde(
        default,
        deserialize_with = "crate::common::deserialize_optional_timestamp",
        serialize_with = "crate::common::serialize_optional_timestamp"
    )]
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "Option<crate::common::jiff_schema::TimestampSchema>")
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_time: Option<Timestamp>,
    /// Cancel the order at this time if it has not filled.
    #[serde(
        default,
        deserialize_with = "crate::common::deserialize_optional_timestamp",
        serialize_with = "crate::common::serialize_optional_timestamp"
    )]
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "Option<crate::common::jiff_schema::TimestampSchema>")
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_time: Option<Timestamp>,
    /// The price at which a conditional order activates.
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
    pub activation_price: Option<rust_decimal::Decimal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order_leg_collection: Vec<OrderRequestLeg>,
    pub order_strategy_type: OrderStrategyType,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_order_strategies: Vec<OrderRequest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OrderRequestLeg {
    pub instruction: OrderInstruction,
    /// Shares or contracts; whole numbers for equities and options. For a
    /// mutual fund, denominated as `quantity_type` says. Sent as a JSON number.
    #[serde(
        deserialize_with = "crate::common::exact_decimal::deserialize",
        serialize_with = "crate::common::exact_decimal::serialize_number"
    )]
    #[cfg_attr(feature = "schemars", schemars(with = "crate::common::QuantityNumber"))]
    pub quantity: rust_decimal::Decimal,
    pub instrument: OrderRequestInstrument,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_effect: Option<PositionEffect>,
    /// Mutual funds only: whether `quantity` is shares, dollars or the whole
    /// position.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity_type: Option<QuantityType>,
    /// Mutual funds only: what happens to dividends and capital gains.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_cap_gains: Option<DivCapGains>,
    /// Mutual funds only: the fund an `EXCHANGE` moves into.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_symbol: Option<String>,
}

/// Dividend and capital-gain handling on a mutual-fund leg (`divCapGains`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum DivCapGains {
    Reinvest,
    Payout,
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OrderRequestInstrument {
    pub symbol: String,
    pub asset_type: AssetType,
}

/// The request that would place `order` again, to edit for a replacement:
/// its strategy, legs, prices and timing, without what Schwab assigned
/// (ID, status, fills) and without its tag, which belongs to the original
/// intent. Fails when a reported number has no exact decimal spelling.
impl TryFrom<&Order> for OrderRequest {
    type Error = ValidationError;

    fn try_from(order: &Order) -> Result<Self, ValidationError> {
        fn exact(field: &str, value: f64) -> Result<rust_decimal::Decimal, ValidationError> {
            crate::common::exact_decimal::parse(&value.to_string())
                .map_err(|e| VE::new(K::OutOfRange, Some(field), e))
        }
        let optional = |field: &str, value: Option<f64>| value.map(|v| exact(field, v)).transpose();
        let strategy_type = order.order_strategy_type.ok_or_else(|| {
            VE::new(
                K::Missing,
                Some("orderStrategyType"),
                "Order is missing orderStrategyType",
            )
        })?;
        let mut legs = Vec::with_capacity(order.order_leg_collection.len());
        for (i, leg) in order.order_leg_collection.iter().enumerate() {
            legs.push(OrderRequestLeg {
                instruction: leg.instruction,
                quantity: exact("quantity", leg.quantity)
                    .map_err(|e| e.within(&format!("orderLegCollection[{i}]")))?,
                instrument: OrderRequestInstrument {
                    symbol: leg.instrument.symbol.clone(),
                    asset_type: leg.instrument.asset_type,
                },
                position_effect: leg.position_effect,
                quantity_type: leg.quantity_type,
                div_cap_gains: leg.div_cap_gains,
                to_symbol: leg.to_symbol.clone(),
            });
        }
        let mut children = Vec::with_capacity(order.child_order_strategies.len());
        for (i, child) in order.child_order_strategies.iter().enumerate() {
            children.push(
                Self::try_from(child)
                    .map_err(|e| e.within(&format!("childOrderStrategies[{i}]")))?,
            );
        }
        let time =
            |field: &str, value: &Option<String>| -> Result<Option<Timestamp>, ValidationError> {
                value
                    .as_deref()
                    .map(|t| {
                        crate::common::parse_schwab_time(t).map_err(|e| {
                            VE::new(K::Structure, Some(field), format!("Invalid {field}: {e}"))
                        })
                    })
                    .transpose()
            };
        Ok(Self {
            session: order.session,
            duration: order.duration,
            order_type: order.order_type,
            complex_order_strategy_type: order.complex_order_strategy_type,
            quantity: optional("quantity", order.quantity)?,
            price: optional("price", order.price)?,
            stop_price: optional("stopPrice", order.stop_price)?,
            stop_price_link_basis: order.stop_price_link_basis,
            stop_price_link_type: order.stop_price_link_type,
            stop_price_offset: optional("stopPriceOffset", order.stop_price_offset)?,
            stop_type: order.stop_type,
            price_link_basis: order.price_link_basis,
            price_link_type: order.price_link_type,
            tax_lot_method: order.tax_lot_method,
            tag: None,
            special_instruction: order.special_instruction,
            requested_destination: order.requested_destination,
            release_time: time("releaseTime", &order.release_time)?,
            cancel_time: time("cancelTime", &order.cancel_time)?,
            activation_price: optional("activationPrice", order.activation_price)?,
            order_leg_collection: legs,
            order_strategy_type: strategy_type,
            child_order_strategies: children,
        })
    }
}

crate::common::wire_enum!(
    QuantityType,
    OrderSession,
    OrderDuration,
    OrderType,
    ComplexOrderStrategyType,
    OrderStrategyType,
    OrderStatus,
    OrderLegType,
    OrderInstruction,
    PositionEffect,
    PriceLinkBasis,
    PriceLinkType,
    StopType,
    TaxLotMethod,
    SpecialInstruction,
    RequestedDestination,
    OrderActivityType,
    TransactionType,
    TransactionStatus,
    SubAccount,
    TransactionActivityType,
    FeeType,
    DivCapGains,
);

/// Strategies nest at most this many levels, the root counting as one.
const MAX_STRATEGY_DEPTH: usize = 8;
/// Maximum number of legs on a single order node.
const MAX_LEGS: usize = 32;
/// Maximum number of direct children on a single order node.
const MAX_CHILDREN: usize = 32;
/// Maximum total nodes across an entire strategy tree.
const MAX_STRATEGY_NODES: usize = 64;

/// The longest `tag` an order may carry, in characters. Generous (the SDK's
/// own tags are 39); the bound keeps a model-supplied tag from flooding the
/// journal and the operator's approval view.
const MAX_TAG_CHARS: usize = 128;

/// Maximum length in characters for non-option instrument symbols.
const MAX_SYMBOL_CHARS: usize = 64;

/// Unicode Format (`Cf`) and BiDi control characters that can visually spoof
/// tags or symbols in approval UIs and terminals.
fn is_format_or_bidi(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

/// What an executable order type takes. `true` means required, `false`
/// forbidden; the trailing link fields are required together.
struct TypeRules {
    price: bool,
    stop_price: bool,
    trailing: bool,
    /// `priceLinkBasis`/`priceLinkType` (a linked limit) are allowed.
    price_link: bool,
    /// `stopType` is meaningful.
    stop_type: bool,
    /// Net-priced: needs two or more legs.
    net: bool,
}

impl OrderType {
    /// Submission rules for this type; `None` for types Schwab reports but
    /// does not accept on a new order.
    fn rules(self) -> Option<TypeRules> {
        let base = TypeRules {
            price: false,
            stop_price: false,
            trailing: false,
            price_link: false,
            stop_type: false,
            net: false,
        };
        Some(match self {
            Self::Market | Self::MarketOnClose => base,
            Self::Limit | Self::LimitOnClose => TypeRules {
                price: true,
                ..base
            },
            Self::Stop => TypeRules {
                stop_price: true,
                stop_type: true,
                ..base
            },
            Self::StopLimit => TypeRules {
                price: true,
                stop_price: true,
                stop_type: true,
                ..base
            },
            Self::TrailingStop => TypeRules {
                trailing: true,
                stop_type: true,
                ..base
            },
            Self::TrailingStopLimit => TypeRules {
                price: true,
                trailing: true,
                price_link: true,
                stop_type: true,
                ..base
            },
            Self::NetDebit | Self::NetCredit => TypeRules {
                price: true,
                net: true,
                ..base
            },
            Self::NetZero => TypeRules { net: true, ..base },
            Self::Cabinet | Self::NonMarketable | Self::Exercise | Self::Unknown => return None,
        })
    }
}

impl OrderRequest {
    /// Validates structure without silently rounding prices: every field
    /// the order type takes and none it does not, instructions that fit the
    /// asset, whole shares and contracts, canonical symbols, extended hours
    /// only for limit orders. Broker eligibility, buying power and
    /// asset-specific increments still require a preview.
    pub fn validate(&self) -> Result<(), ValidationError> {
        let mut nodes = 0usize;
        self.validate_depth(1, &mut nodes)
    }

    fn validate_depth(&self, depth: usize, nodes: &mut usize) -> Result<(), ValidationError> {
        use crate::common::known;
        if depth > MAX_STRATEGY_DEPTH {
            return Err(VE::new(
                K::Structure,
                None,
                format!("Order strategies nest at most {MAX_STRATEGY_DEPTH} levels"),
            ));
        }
        *nodes = nodes.saturating_add(1);
        if *nodes > MAX_STRATEGY_NODES {
            return Err(VE::new(
                K::Structure,
                None,
                format!("Order strategy exceeds {MAX_STRATEGY_NODES} total nodes"),
            ));
        }
        if self.order_leg_collection.len() > MAX_LEGS {
            return Err(VE::new(
                K::Structure,
                Some("orderLegCollection"),
                format!("An order may contain at most {MAX_LEGS} legs"),
            ));
        }
        if self.child_order_strategies.len() > MAX_CHILDREN {
            return Err(VE::new(
                K::Structure,
                Some("childOrderStrategies"),
                format!("An order may contain at most {MAX_CHILDREN} child strategies"),
            ));
        }
        known("session", self.session.as_ref())?;
        known("duration", self.duration.as_ref())?;
        known("orderType", self.order_type.as_ref())?;
        known(
            "complexOrderStrategyType",
            self.complex_order_strategy_type.as_ref(),
        )?;
        known("stopPriceLinkBasis", self.stop_price_link_basis.as_ref())?;
        known("stopPriceLinkType", self.stop_price_link_type.as_ref())?;
        known("stopType", self.stop_type.as_ref())?;
        known("priceLinkBasis", self.price_link_basis.as_ref())?;
        known("priceLinkType", self.price_link_type.as_ref())?;
        known("taxLotMethod", self.tax_lot_method.as_ref())?;
        known("specialInstruction", self.special_instruction.as_ref())?;
        known("requestedDestination", self.requested_destination.as_ref())?;
        known("orderStrategyType", Some(&self.order_strategy_type))?;
        if let Some(tag) = &self.tag
            && (tag.trim().is_empty()
                || tag.chars().any(|c| c.is_control() || is_format_or_bidi(c))
                || tag.chars().count() > MAX_TAG_CHARS)
        {
            return Err(VE::new(
                K::Structure,
                Some("tag"),
                format!(
                    "tag must be non-blank, at most {MAX_TAG_CHARS} characters, and free of \
                     control characters or format/BiDi characters"
                ),
            ));
        }
        for (name, value) in [
            ("quantity", self.quantity),
            ("price", self.price),
            ("stopPrice", self.stop_price),
            ("stopPriceOffset", self.stop_price_offset),
            ("activationPrice", self.activation_price),
        ] {
            if value.is_some_and(|v| v <= rust_decimal::Decimal::ZERO) {
                return Err(VE::new(
                    K::OutOfRange,
                    Some(name),
                    format!("{name} must be positive"),
                ));
            }
        }
        if let (Some(release), Some(cancel)) = (self.release_time, self.cancel_time)
            && cancel <= release
        {
            return Err(VE::new(
                K::Structure,
                Some("cancelTime"),
                "cancelTime must be after releaseTime",
            ));
        }
        match self.order_strategy_type {
            OrderStrategyType::Oco => self.validate_oco_parent()?,
            OrderStrategyType::Single | OrderStrategyType::Trigger => self.validate_executable()?,
            _ => {
                return Err(VE::new(
                    K::Unsupported,
                    Some("orderStrategyType"),
                    "Only SINGLE, OCO, and TRIGGER strategies can be submitted",
                ));
            }
        }
        for (i, child) in self.child_order_strategies.iter().enumerate() {
            child
                .validate_depth(depth + 1, nodes)
                .map_err(|e| e.within(&format!("childOrderStrategies[{i}]")))?;
        }
        Ok(())
    }

    /// An OCO parent only groups its two children; anything executable on
    /// it would be ignored or misread.
    fn validate_oco_parent(&self) -> Result<(), ValidationError> {
        let executable = self.session.is_some()
            || self.duration.is_some()
            || self.order_type.is_some()
            || self.complex_order_strategy_type.is_some()
            || self.quantity.is_some()
            || self.price.is_some()
            || self.stop_price.is_some()
            || self.stop_price_link_basis.is_some()
            || self.stop_price_link_type.is_some()
            || self.stop_price_offset.is_some()
            || self.stop_type.is_some()
            || self.price_link_basis.is_some()
            || self.price_link_type.is_some()
            || self.tax_lot_method.is_some()
            || self.special_instruction.is_some()
            || self.requested_destination.is_some()
            || self.release_time.is_some()
            || self.cancel_time.is_some()
            || self.activation_price.is_some()
            || !self.order_leg_collection.is_empty();
        if self.child_order_strategies.len() != 2 || executable {
            return Err(VE::new(
                K::Structure,
                None,
                "OCO must contain exactly two children and no executable parent",
            ));
        }
        Ok(())
    }

    fn validate_executable(&self) -> Result<(), ValidationError> {
        let missing = [
            ("orderType", self.order_type.is_none()),
            ("session", self.session.is_none()),
            ("duration", self.duration.is_none()),
            ("orderLegCollection", self.order_leg_collection.is_empty()),
        ]
        .into_iter()
        .find_map(|(field, absent)| absent.then_some(field));
        let (Some(kind), Some(session), Some(duration), None) =
            (self.order_type, self.session, self.duration, missing)
        else {
            return Err(VE::new(
                K::Missing,
                missing,
                "Executable orders require legs, session, duration, and orderType",
            ));
        };
        let name = serde_json::to_value(kind).unwrap_or_default();
        let name = name.as_str().unwrap_or("this order type");
        let rules = kind.rules().ok_or_else(|| {
            VE::new(
                K::Unsupported,
                Some("orderType"),
                format!("{name} orders cannot be submitted"),
            )
        })?;
        let field = |present: bool, required: bool, field: &str| -> Result<(), ValidationError> {
            match (present, required) {
                (false, true) => Err(VE::new(
                    K::Missing,
                    Some(field),
                    format!("{name} requires {field}"),
                )),
                (true, false) => Err(VE::new(
                    K::NotAllowed,
                    Some(field),
                    format!("{name} does not take {field}"),
                )),
                _ => Ok(()),
            }
        };
        field(self.price.is_some(), rules.price, "price")?;
        field(self.stop_price.is_some(), rules.stop_price, "stopPrice")?;
        for (present, f) in [
            (self.stop_price_offset.is_some(), "stopPriceOffset"),
            (self.stop_price_link_basis.is_some(), "stopPriceLinkBasis"),
            (self.stop_price_link_type.is_some(), "stopPriceLinkType"),
        ] {
            field(present, rules.trailing, f)?;
        }
        if self.price_link_basis.is_some() != self.price_link_type.is_some() {
            return Err(VE::new(
                K::Missing,
                Some(if self.price_link_basis.is_some() {
                    "priceLinkType"
                } else {
                    "priceLinkBasis"
                }),
                "priceLinkBasis and priceLinkType go together",
            ));
        }
        if self.price_link_basis.is_some() && !rules.price_link {
            field(true, false, "priceLinkBasis")?;
        }
        if self.stop_type.is_some() && !rules.stop_type {
            field(true, false, "stopType")?;
        }
        if rules.trailing {
            if self.stop_price_link_basis == Some(PriceLinkBasis::Manual) {
                return Err(VE::new(
                    K::OutOfRange,
                    Some("stopPriceLinkBasis"),
                    "A trailing stop cannot trail a MANUAL basis",
                ));
            }
            if self.stop_price_link_type == Some(PriceLinkType::Percent)
                && self
                    .stop_price_offset
                    .is_some_and(|o| o >= rust_decimal::Decimal::ONE_HUNDRED)
            {
                return Err(VE::new(
                    K::OutOfRange,
                    Some("stopPriceOffset"),
                    "A percentage trailing offset must be below 100",
                ));
            }
        }
        if rules.net && self.order_leg_collection.len() < 2 {
            return Err(VE::new(
                K::Structure,
                Some("orderLegCollection"),
                format!("{name} needs two or more legs"),
            ));
        }
        if session != OrderSession::Normal && kind != OrderType::Limit {
            return Err(VE::new(
                K::Structure,
                Some("session"),
                "Extended-hours sessions accept only LIMIT orders",
            ));
        }
        if matches!(kind, OrderType::MarketOnClose | OrderType::LimitOnClose)
            && (session != OrderSession::Normal || duration != OrderDuration::Day)
        {
            return Err(VE::new(
                K::Structure,
                Some(if session != OrderSession::Normal {
                    "session"
                } else {
                    "duration"
                }),
                format!("{name} requires the NORMAL session and DAY duration"),
            ));
        }
        // Measured against Schwab in 2026: an equity order with any other
        // duration answers 400 "Invalid value".
        let equity = self.order_leg_collection.iter().all(|leg| {
            matches!(
                leg.instrument.asset_type,
                AssetType::Equity | AssetType::CollectiveInvestment
            )
        });
        if equity
            && !matches!(
                duration,
                OrderDuration::Day | OrderDuration::Gtc | OrderDuration::FillOrKill
            )
        {
            return Err(VE::new(
                K::Structure,
                Some("duration"),
                "Equity orders take DAY, GOOD_TILL_CANCEL or FILL_OR_KILL",
            ));
        }
        if self
            .order_leg_collection
            .iter()
            .any(|leg| leg.instrument.asset_type == AssetType::MutualFund)
            && (session != OrderSession::Normal
                || duration != OrderDuration::Day
                || kind != OrderType::Market)
        {
            return Err(VE::new(
                K::Structure,
                Some(if session != OrderSession::Normal {
                    "session"
                } else if duration != OrderDuration::Day {
                    "duration"
                } else {
                    "orderType"
                }),
                "Mutual fund orders require NORMAL session, DAY duration, and MARKET orderType",
            ));
        }
        let all_whole_non_mutual = self
            .order_leg_collection
            .iter()
            .all(|leg| leg.instrument.asset_type != AssetType::MutualFund);
        if all_whole_non_mutual
            && let Some(q) = self.quantity
            && !q.fract().is_zero()
        {
            return Err(VE::new(
                K::NotWhole,
                Some("quantity"),
                "quantity must be a whole number for non-mutual-fund orders",
            ));
        }
        let single = self.order_leg_collection.len() == 1;
        for (i, leg) in self.order_leg_collection.iter().enumerate() {
            leg.validate()
                .map_err(|e| e.within(&format!("orderLegCollection[{i}]")))?;
            // Schwab reports a complex order's unit count here: every leg
            // trades a whole multiple of it (a 1x2 ratio of 5 has legs of 5
            // and 10), and a single leg trades exactly it.
            let fits = |q: rust_decimal::Decimal| {
                if single {
                    q == leg.quantity
                } else {
                    leg.quantity.checked_rem(q).is_some_and(|rem| rem.is_zero())
                }
            };
            if self.quantity.is_some_and(|q| !fits(q)) {
                return Err(VE::new(
                    K::Structure,
                    Some("quantity"),
                    if single {
                        "quantity must equal the leg's quantity; size orders on the legs"
                    } else {
                        "quantity is the unit count; every leg's quantity must be a whole \
                         multiple of it"
                    },
                ));
            }
        }
        if !single
            && all_whole_non_mutual
            && let Some(q) = self.quantity
        {
            let mut legs_gcd = self.order_leg_collection[0].quantity.abs();
            for leg in &self.order_leg_collection[1..] {
                let mut a = legs_gcd;
                let mut b = leg.quantity.abs();
                while !b.is_zero() {
                    let Some(rem) = a.checked_rem(b) else {
                        return Err(VE::new(
                            K::OutOfRange,
                            Some("quantity"),
                            "quantity arithmetic overflow",
                        ));
                    };
                    (a, b) = (b, rem);
                }
                legs_gcd = a;
            }
            if q != legs_gcd {
                return Err(VE::new(
                    K::Structure,
                    Some("quantity"),
                    "quantity must equal the greatest common divisor of the leg quantities",
                ));
            }
        }
        self.validate_leg_set(kind, session)?;
        match (
            self.order_strategy_type,
            self.child_order_strategies.is_empty(),
        ) {
            (OrderStrategyType::Single, false) => Err(VE::new(
                K::Structure,
                Some("childOrderStrategies"),
                "SINGLE cannot contain child strategies",
            )),
            (OrderStrategyType::Trigger, true) => Err(VE::new(
                K::Missing,
                Some("childOrderStrategies"),
                "TRIGGER requires child strategies",
            )),
            _ => Ok(()),
        }
    }

    /// Rules over the legs together, which Schwab enforces and answers 400
    /// for: options trade only in the regular session; several legs are
    /// priced as one (`NET_DEBIT`, `NET_CREDIT`, `NET_ZERO` or `MARKET`); no
    /// leg repeats another; a named strategy has its number of legs, on one
    /// underlying; a trailing offset in ticks is a whole number of ticks.
    fn validate_leg_set(
        &self,
        kind: OrderType,
        session: OrderSession,
    ) -> Result<(), ValidationError> {
        let legs = &self.order_leg_collection;
        let options: Vec<OptionSymbol> = legs
            .iter()
            .filter(|leg| leg.instrument.asset_type == AssetType::Option)
            .filter_map(|leg| leg.instrument.symbol.parse().ok())
            .collect();
        if !options.is_empty() && session != OrderSession::Normal {
            return Err(VE::new(
                K::Structure,
                Some("session"),
                "Options trade only in the NORMAL session",
            ));
        }
        if legs.len() > 1
            && !matches!(
                kind,
                OrderType::NetDebit | OrderType::NetCredit | OrderType::NetZero | OrderType::Market
            )
        {
            return Err(VE::new(
                K::Structure,
                Some("orderType"),
                "Several legs are priced together: NET_DEBIT, NET_CREDIT, NET_ZERO or MARKET",
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(legs.len());
        let mut sides: std::collections::HashMap<&str, bool> =
            std::collections::HashMap::with_capacity(legs.len());
        for (i, leg) in legs.iter().enumerate() {
            if !seen.insert((leg.instrument.symbol.as_str(), leg.instruction)) {
                return Err(VE::new(
                    K::Structure,
                    Some(&format!("orderLegCollection[{i}]")),
                    "A leg repeats another; trade the combined quantity on one leg",
                ));
            }
            if let Some(buys) = leg.instruction.buys() {
                if let Some(&prev_buys) = sides.get(leg.instrument.symbol.as_str()) {
                    if prev_buys != buys {
                        return Err(VE::new(
                            K::Structure,
                            Some(&format!("orderLegCollection[{i}]")),
                            "Opposing instructions on the same symbol are not allowed in one order",
                        ));
                    }
                } else {
                    sides.insert(leg.instrument.symbol.as_str(), buys);
                }
            }
        }
        use ComplexOrderStrategyType as C;
        if let Some(strategy) = self.complex_order_strategy_type {
            let pure_option = matches!(
                strategy,
                C::Vertical
                    | C::BackRatio
                    | C::Calendar
                    | C::Diagonal
                    | C::Straddle
                    | C::Strangle
                    | C::Butterfly
                    | C::Condor
                    | C::IronCondor
                    | C::DoubleDiagonal
                    | C::UnbalancedButterfly
                    | C::UnbalancedCondor
                    | C::UnbalancedIronCondor
                    | C::UnbalancedVerticalRoll
            );
            if pure_option {
                for (i, leg) in legs.iter().enumerate() {
                    if leg.instrument.asset_type != AssetType::Option {
                        return Err(VE::new(
                            K::Structure,
                            Some(&format!("orderLegCollection[{i}].instrument.assetType")),
                            format!("{strategy:?} requires OPTION assetType on every leg"),
                        ));
                    }
                }
            }
            let expected = match strategy {
                C::Vertical
                | C::BackRatio
                | C::Calendar
                | C::Diagonal
                | C::Straddle
                | C::Strangle
                | C::CollarSynthetic
                | C::Covered => Some(2),
                C::Butterfly | C::UnbalancedButterfly | C::CollarWithStock => Some(3),
                C::Condor
                | C::IronCondor
                | C::VerticalRoll
                | C::DoubleDiagonal
                | C::UnbalancedCondor
                | C::UnbalancedIronCondor
                | C::UnbalancedVerticalRoll => Some(4),
                _ => None,
            };
            if expected.is_some_and(|n| n != legs.len()) {
                return Err(VE::new(
                    K::Structure,
                    Some("orderLegCollection"),
                    format!("{strategy:?} takes {} legs", expected.unwrap_or_default()),
                ));
            }
            // A named strategy is on one underlying; a covered or collared
            // position's stock is that underlying.
            if expected.is_some() {
                let mut underlyings = options.iter().map(OptionSymbol::underlying).chain(
                    legs.iter()
                        .filter(|leg| leg.instrument.asset_type != AssetType::Option)
                        .map(|leg| leg.instrument.symbol.as_str()),
                );
                if let Some(first) = underlyings.next()
                    && underlyings.any(|u| u != first)
                {
                    return Err(VE::new(
                        K::Structure,
                        Some("orderLegCollection"),
                        format!("{strategy:?} legs must share one underlying"),
                    ));
                }
            }
        }
        if self.stop_price_link_type == Some(PriceLinkType::Tick)
            && self.stop_price_offset.is_some_and(|o| !o.fract().is_zero())
        {
            return Err(VE::new(
                K::NotWhole,
                Some("stopPriceOffset"),
                "A trailing offset in ticks is a whole number of ticks",
            ));
        }
        Ok(())
    }

    /// Enforce a caller-supplied broker/asset tick size on every price and
    /// on a trailing offset expressed as a value; never round implicitly.
    pub fn validate_price_increment(
        &self,
        tick: rust_decimal::Decimal,
    ) -> Result<(), ValidationError> {
        self.validate()?;
        self.validate_ticks(tick)
    }

    fn validate_ticks(&self, tick: rust_decimal::Decimal) -> Result<(), ValidationError> {
        if tick <= rust_decimal::Decimal::ZERO {
            return Err(VE::new(
                K::OutOfRange,
                None,
                "Tick size must be finite and positive",
            ));
        }
        let value_offset = self
            .stop_price_offset
            .filter(|_| self.stop_price_link_type == Some(PriceLinkType::Value));
        for (field, price) in [
            ("price", self.price),
            ("stopPrice", self.stop_price),
            ("stopPriceOffset", value_offset),
            ("activationPrice", self.activation_price),
        ] {
            if price
                .is_some_and(|price| price.checked_rem(tick) != Some(rust_decimal::Decimal::ZERO))
            {
                return Err(VE::new(
                    K::Tick,
                    Some(field),
                    "Price does not match the supplied tick size",
                ));
            }
        }
        for (i, child) in self.child_order_strategies.iter().enumerate() {
            child
                .validate_ticks(tick)
                .map_err(|e| e.within(&format!("childOrderStrategies[{i}]")))?;
        }
        Ok(())
    }
}

impl OrderRequestLeg {
    /// The leg-level rules [`OrderRequest::validate`] applies to each leg.
    ///
    /// Legs may be equities (and ETFs, which positions report as
    /// `COLLECTIVE_INVESTMENT`), options or mutual funds; other asset types
    /// are refused rather than sent unchecked.
    pub fn validate(&self) -> Result<(), ValidationError> {
        use crate::common::known;
        use OrderInstruction as I;
        known("instruction", Some(&self.instruction))?;
        known("positionEffect", self.position_effect.as_ref())?;
        known("instrument.assetType", Some(&self.instrument.asset_type))?;
        known("quantityType", self.quantity_type.as_ref())?;
        known("divCapGains", self.div_cap_gains.as_ref())?;
        let symbol = &self.instrument.symbol;
        let is_option = self.instrument.asset_type == AssetType::Option;
        if symbol.trim().is_empty()
            || symbol.trim() != symbol
            || symbol.bytes().any(|b| b.is_ascii_lowercase())
            || symbol
                .chars()
                .any(|c| c.is_control() || is_format_or_bidi(c))
            || (!is_option
                && (symbol.chars().count() > MAX_SYMBOL_CHARS
                    || symbol.chars().any(char::is_whitespace)))
        {
            return Err(VE::new(
                K::Symbol,
                Some("instrument.symbol"),
                format!(
                    "Instrument symbol {symbol:?} must be non-empty, upper case, unpadded, \
                     at most {MAX_SYMBOL_CHARS} characters (for non-options), and free of \
                     control characters, format/BiDi characters, or internal whitespace"
                ),
            ));
        }
        if let Some(effect) = self.position_effect {
            let contradicts = matches!(
                (self.instruction, effect),
                (
                    I::BuyToOpen | I::SellToOpen | I::SellShort | I::SellShortExempt,
                    PositionEffect::Closing,
                ) | (
                    I::BuyToClose | I::SellToClose | I::BuyToCover,
                    PositionEffect::Opening,
                )
            );
            if contradicts {
                return Err(VE::new(
                    K::Structure,
                    Some("positionEffect"),
                    format!(
                        "positionEffect {effect:?} contradicts instruction {:?}",
                        self.instruction
                    ),
                ));
            }
        }
        if self.quantity <= rust_decimal::Decimal::ZERO {
            return Err(VE::new(
                K::OutOfRange,
                Some("quantity"),
                "Leg quantity must be positive",
            ));
        }
        let whole = self.quantity.fract().is_zero();
        let instruction = |allowed: bool, expected: &str| {
            if allowed {
                Ok(())
            } else {
                Err(VE::new(
                    K::NotAllowed,
                    Some("instruction"),
                    format!(
                        "{:?} does not fit this asset type; it takes {expected}",
                        self.instruction
                    ),
                ))
            }
        };
        let not_whole = |message: &str| VE::new(K::NotWhole, Some("quantity"), message);
        match self.instrument.asset_type {
            AssetType::Equity | AssetType::CollectiveInvestment => {
                instruction(
                    matches!(
                        self.instruction,
                        I::Buy | I::Sell | I::SellShort | I::BuyToCover | I::SellShortExempt
                    ),
                    "BUY, SELL, SELL_SHORT, SELL_SHORT_EXEMPT or BUY_TO_COVER",
                )?;
                if !whole {
                    return Err(not_whole("Equity orders are for whole shares"));
                }
            }
            AssetType::Option => {
                instruction(
                    matches!(
                        self.instruction,
                        I::BuyToOpen | I::BuyToClose | I::SellToOpen | I::SellToClose
                    ),
                    "BUY_TO_OPEN, BUY_TO_CLOSE, SELL_TO_OPEN or SELL_TO_CLOSE",
                )?;
                symbol
                    .parse::<OptionSymbol>()
                    .map_err(|e| e.within("instrument.symbol"))?;
                if !whole {
                    return Err(not_whole("Option orders are for whole contracts"));
                }
            }
            AssetType::MutualFund => {
                instruction(
                    matches!(self.instruction, I::Buy | I::Sell | I::Exchange),
                    "BUY, SELL or EXCHANGE",
                )?;
            }
            _ => {
                return Err(VE::new(
                    K::Unsupported,
                    Some("instrument.assetType"),
                    "Order legs may be EQUITY, COLLECTIVE_INVESTMENT, OPTION or MUTUAL_FUND",
                ));
            }
        }
        if self.instrument.asset_type != AssetType::MutualFund {
            for (present, field) in [
                (self.quantity_type.is_some(), "quantityType"),
                (self.div_cap_gains.is_some(), "divCapGains"),
                (self.to_symbol.is_some(), "toSymbol"),
            ] {
                if present {
                    return Err(VE::new(
                        K::NotAllowed,
                        Some(field),
                        "quantityType, divCapGains and toSymbol apply to mutual funds only",
                    ));
                }
            }
        }
        if (self.instruction == I::Exchange) != self.to_symbol.is_some() {
            return Err(VE::new(
                K::Structure,
                Some("toSymbol"),
                "EXCHANGE takes a toSymbol, and only EXCHANGE does",
            ));
        }
        if let Some(to_symbol) = &self.to_symbol {
            if to_symbol.trim().is_empty()
                || to_symbol.trim() != to_symbol
                || to_symbol.bytes().any(|b| b.is_ascii_lowercase())
                || to_symbol
                    .chars()
                    .any(|c| c.is_control() || is_format_or_bidi(c) || c.is_whitespace())
                || to_symbol.chars().count() > MAX_SYMBOL_CHARS
            {
                return Err(VE::new(
                    K::Symbol,
                    Some("toSymbol"),
                    format!(
                        "Destination symbol {to_symbol:?} must be non-empty, upper case, \
                         unpadded, at most {MAX_SYMBOL_CHARS} characters, and free of \
                         control characters, format/BiDi characters, or internal whitespace"
                    ),
                ));
            }
            if to_symbol == symbol {
                return Err(VE::new(
                    K::Structure,
                    Some("toSymbol"),
                    "EXCHANGE toSymbol must differ from instrument.symbol",
                ));
            }
        }
        Ok(())
    }
}
