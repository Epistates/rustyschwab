//! Market data types for quotes, price history, options, and instruments.
//!
//! This module contains all types related to market data retrieval from the
//! Schwab API, including:
//!
//! - Real-time and delayed quotes
//! - Historical price data (candles)
//! - Options chains and Greeks
//! - Market movers and screeners
//! - Instrument lookups
//!
//! # Field Naming
//!
//! All fields use `camelCase` serialization to match the Schwab API exactly.
//! Rust fields use `snake_case` as per Rust conventions.

use crate::common::{AssetMainType, AssetSubType};
use crate::validation::{ValidationError, ValidationError as VE, ValidationErrorKind as K};
use jiff::Timestamp;
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Response from `GET /quotes` and `GET /{symbol}/quotes`.
///
/// Schwab keys the response object **by symbol** — `{"AAPL": {...}}` — rather
/// than wrapping quotes in an array. Invalid identifiers come back under a
/// reserved `errors` key alongside the symbol entries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub struct QuotesResponse {
    /// Partial-failure report for invalid symbols/cusips/SSIDs in the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<QuoteError>,
    /// Quotes keyed by the symbol they were requested with.
    #[serde(flatten)]
    pub quotes: HashMap<String, QuoteItem>,
}

/// Per-request error report embedded in a quotes response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct QuoteError {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid_cusips: Option<Vec<String>>,
    #[serde(rename = "invalidSSIDs")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid_ssids: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid_symbols: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// A single quote item containing various quote data components.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct QuoteItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_main_type: Option<AssetMainType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_sub_type: Option<AssetSubType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub realtime: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssid: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<QuoteQuote>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fundamental: Option<QuoteFundamental>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extended: Option<QuoteExtended>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<QuoteReference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regular: Option<QuoteRegular>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Core quote data including bid/ask, last price, and volume.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct QuoteQuote {
    #[serde(rename = "52WeekHigh")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fifty_two_week_high: Option<f64>,
    #[serde(rename = "52WeekLow")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fifty_two_week_low: Option<f64>,
    #[serde(rename = "askMICId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_mic_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_size: Option<i32>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_time: Option<i64>,
    #[serde(rename = "bidMICId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_mic_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_size: Option<i32>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high_price: Option<f64>,
    #[serde(rename = "lastMICId")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_mic_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_size: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_change: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_volume: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_time: Option<i64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volatility: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_interest: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security_status: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Dividend, earnings and volume fundamentals attached to a quote.
///
/// This is the `fundamental` section of `GET /quotes`; the richer ratio set
/// (margins, leverage, 52-week range) lives on
/// [`InstrumentFundamental`] via `GET /instruments?projection=fundamental`.
/// Volumes arrive as JSON floats (`37498265.0`), so they are `f64` even
/// though they count shares. Dates are ISO-8601 strings
/// (`"2024-08-15T04:00:00Z"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct QuoteFundamental {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg10_days_volume: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg1_year_volume: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declaration_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_amount: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_ex_date: Option<String>,
    /// Dividends per year (`4` for quarterly, `0` when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_freq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_pay_amount: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_pay_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_yield: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund_leverage_factor: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund_strategy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_earnings_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_div_ex_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_div_pay_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pe_ratio: Option<f64>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Extended hours trading data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct QuoteExtended {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_size: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_size: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_size: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extended_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extended_change: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extended_change_percent: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extended_price_time: Option<i64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_time: Option<i64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_volume: Option<i64>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Reference data including symbol description and exchange info.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct QuoteReference {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cusip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Regular market session data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct QuoteRegular {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regular_market_last_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regular_market_net_change: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regular_market_trade_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regular_market_percent_change: Option<f64>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Historical price data response with OHLCV candles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct PriceHistoryResponse {
    pub symbol: String,
    #[serde(default, deserialize_with = "crate::common::null_or_default")]
    pub empty: bool,
    pub previous_close: Option<f64>,
    pub previous_close_date: Option<i64>,
    #[serde(default, deserialize_with = "crate::common::null_or_default")]
    pub candles: Vec<Candle>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// A single OHLCV candlestick data point.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Candle {
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    /// Daily volume on large-cap names exceeds `i32::MAX`; keep this wide.
    pub volume: i64,
    pub datetime: i64,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl Candle {
    /// A candle opening at `datetime` (epoch milliseconds).
    pub fn new(datetime: i64, open: f64, high: f64, low: f64, close: f64, volume: i64) -> Self {
        Self {
            open,
            high,
            low,
            close,
            volume,
            datetime,
            extra: HashMap::new(),
        }
    }
}

impl PriceHistoryResponse {
    /// A history of `candles` for `symbol`, without a previous close.
    pub fn new(symbol: impl Into<String>, candles: Vec<Candle>) -> Self {
        Self {
            symbol: symbol.into(),
            empty: candles.is_empty(),
            previous_close: None,
            previous_close_date: None,
            candles,
            extra: HashMap::new(),
        }
    }
}

/// Options chain response with calls and puts organized by expiration and strike.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct OptionChainResponse {
    #[serde(default, deserialize_with = "crate::common::null_or_default")]
    pub symbol: String,
    pub status: Option<String>,
    pub strategy: Option<String>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    pub interval: Option<f64>,
    pub is_delayed: Option<bool>,
    pub underlying: Option<UnderlyingQuote>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    pub number_of_contracts: Option<i32>,
    /// Schwab returned only part of the chain asked for: narrow the
    /// request (strike count, range, dates) to see the rest.
    pub is_chain_truncated: Option<bool>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    pub underlying_price: Option<f64>,
    pub is_index: Option<bool>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    pub interest_rate: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    pub volatility: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    pub days_to_expiration: Option<f64>,
    pub call_exp_date_map: Option<ExpDateStrikeMap>,
    pub put_exp_date_map: Option<ExpDateStrikeMap>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Map of expiration dates to strike prices to option contracts.
pub type ExpDateStrikeMap = HashMap<String, HashMap<String, Vec<OptionContract>>>;

/// Quote data for the underlying security of an options chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct UnderlyingQuote {
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_size: Option<i32>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_size: Option<i32>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delayed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange_name: Option<String>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fifty_two_week_high: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fifty_two_week_low: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark_change: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark_percent_change: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent_change: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Zero-allocation deserializer for `OptionContract::expiration_date`,
/// tolerating `null` (`""`) and integer epoch-ms (converted to Schwab UTC
/// RFC 3339 string when in `Timestamp` range, otherwise decimal string).
fn expiration_date_or_default<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    use serde::de::{self, Visitor};
    use std::fmt;

    struct ExpirationDate;

    impl Visitor<'_> for ExpirationDate {
        type Value = String;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an expiration date string, integer epoch milliseconds, or null")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(String::new())
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(String::new())
        }

        fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
            Ok(s.to_owned())
        }

        fn visit_string<E: de::Error>(self, s: String) -> Result<Self::Value, E> {
            Ok(s)
        }

        fn visit_i64<E: de::Error>(self, ms: i64) -> Result<Self::Value, E> {
            Ok(Timestamp::from_millisecond(ms)
                .map(crate::common::schwab_timestamp)
                .unwrap_or_else(|_| ms.to_string()))
        }

        fn visit_u64<E: de::Error>(self, ms: u64) -> Result<Self::Value, E> {
            Ok(i64::try_from(ms)
                .ok()
                .and_then(|v| Timestamp::from_millisecond(v).ok())
                .map(crate::common::schwab_timestamp)
                .unwrap_or_else(|| ms.to_string()))
        }
    }

    de.deserialize_any(ExpirationDate)
}

/// A single option contract with pricing and Greeks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct OptionContract {
    pub put_call: String,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange_name: Option<String>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_size: Option<i32>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_size: Option<i32>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_size: Option<i32>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_price: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_volume: Option<i64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_time_in_long: Option<i64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_time_in_long: Option<i64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_change: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volatility: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theoretical_option_value: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theoretical_volatility: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_value: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_interest: Option<i32>,
    #[serde(rename = "inTheMoney")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_in_the_money: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_divident: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub non_standard: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub penny_pilot: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mini: Option<bool>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intrinsic_value: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extrinsic_value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_root: Option<String>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent_change: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark_change: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark_percent_change: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exercise_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliverable_note: Option<String>,
    #[serde(default, deserialize_with = "crate::common::lenient_f64_or_default")]
    pub strike_price: f64,
    #[serde(default, deserialize_with = "expiration_date_or_default")]
    pub expiration_date: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiration_type: Option<String>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i32")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_to_expiration: Option<i32>,
    #[serde(default, deserialize_with = "crate::common::integral_opt_i64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_trading_day: Option<i64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settlement_type: Option<String>,
    #[serde(rename = "optionDeliverablesList")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliverables: Option<Vec<serde_json::Value>>,
    #[serde(flatten)]
    pub greeks: Greeks,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Option Greeks for risk assessment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Greeks {
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gamma: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theta: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vega: Option<f64>,
    #[serde(default, deserialize_with = "crate::common::lenient_opt_f64")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rho: Option<f64>,
}

/// Response containing available option expirations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ExpirationChainResponse {
    pub symbol: Option<String>,
    #[serde(
        default,
        rename = "expirationList",
        deserialize_with = "crate::common::null_or_default"
    )]
    pub expirations: Vec<ExpirationItem>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// A single option expiration date entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ExpirationItem {
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "crate::common::jiff_schema::DateSchema")
    )]
    pub expiration_date: Date,
    #[serde(default)]
    pub days_to_expiration: i32,
    #[serde(default)]
    pub expiration_type: String,
    #[serde(default)]
    pub standard: bool,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Response containing market movers/screener results.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct MoversResponse {
    #[serde(default, deserialize_with = "crate::common::null_or_default")]
    pub screeners: Vec<MoverItem>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// A single market mover item.
///
/// The live `/movers` payload carries `lastPrice`, `netChange`,
/// `netPercentChange`, `volume`, `marketShare` and `trades` and no
/// `direction`; the developer portal's example instead shows `last`,
/// `change` and `direction`. Both spellings decode, every field but
/// `symbol` is optional, and anything else lands in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct MoverItem {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_change: Option<f64>,
    /// Net change as a fraction of the previous close.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_percent_change: Option<f64>,
    /// Shares traded in the mover's own listing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<i64>,
    /// Volume across the index or universe the movers were drawn from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_volume: Option<i64>,
    /// This mover's share of `total_volume`, in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trades: Option<i64>,
    /// Portal-example spelling of `last_price`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<f64>,
    /// Portal-example spelling of `net_change`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<f64>,
    /// Portal-example only; `None` otherwise or for an unknown value.
    #[serde(default, deserialize_with = "crate::common::lenient")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Direction of price movement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Direction {
    /// Price moving up
    Up,
    /// Price moving down
    Down,
}

/// Response containing instrument search results.
///
/// Schwab wraps the result list in an `instruments` key:
/// `{"instruments": [...]}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub struct InstrumentsResponse {
    #[serde(default, deserialize_with = "crate::common::null_or_default")]
    pub instruments: Vec<Instrument>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// An instrument (security) with basic info and optional fundamentals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Instrument {
    /// Market Data's classification, the same value set as
    /// `assetMainType` on quotes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_type: Option<AssetMainType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cusip: Option<String>,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fundamental: Option<InstrumentFundamental>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Fundamental data returned by `GET /instruments?projection=fundamental`.
///
/// Dates are Schwab's `"2024-08-12 00:00:00.0"` strings, not epoch millis.
/// Volumes are `f64` because Schwab is inconsistent about sending them as
/// integers or floats between endpoints; `f64` decodes both.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct InstrumentFundamental {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high52: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low52: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_amount: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_yield: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pe_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peg_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pb_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pcf_ratio: Option<f64>,
    #[serde(rename = "grossMarginTTM")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gross_margin_ttm: Option<f64>,
    #[serde(rename = "grossMarginMRQ")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gross_margin_mrq: Option<f64>,
    #[serde(rename = "netProfitMarginTTM")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_profit_margin_ttm: Option<f64>,
    #[serde(rename = "netProfitMarginMRQ")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_profit_margin_mrq: Option<f64>,
    #[serde(rename = "operatingMarginTTM")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operating_margin_ttm: Option<f64>,
    #[serde(rename = "operatingMarginMRQ")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operating_margin_mrq: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub return_on_equity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub return_on_assets: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub return_on_investment: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quick_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interest_coverage: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_debt_to_capital: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lt_debt_to_equity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_debt_to_equity: Option<f64>,
    #[serde(rename = "epsTTM")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eps_ttm: Option<f64>,
    #[serde(rename = "epsChangePercentTTM")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eps_change_percent_ttm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eps_change_year: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eps_change: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev_change_year: Option<f64>,
    #[serde(rename = "revChangeTTM")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev_change_ttm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev_change_in: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shares_outstanding: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_cap_float: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_cap: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub book_value_per_share: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_int_to_float: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_int_day_to_cover: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_growth_rate3_year: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_pay_amount: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_pay_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub beta: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vol1_day_avg: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vol10_day_avg: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vol3_month_avg: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg10_days_volume: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg1_day_volume: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg3_month_volume: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declaration_date: Option<String>,
    /// Dividends per year (`4` for quarterly, `0` when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_freq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dtn_volume: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_dividend_pay_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_dividend_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund_leverage_factor: Option<f64>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Quote sections selectable via the `fields` query parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum QuoteField {
    /// Every section (Schwab's default when `fields` is omitted)
    All,
    /// Bid/ask, last, volume — [`QuoteItem::quote`]
    Quote,
    /// Ratios, dividends, margins — [`QuoteItem::fundamental`]
    Fundamental,
    /// Pre/post-market prints — [`QuoteItem::extended`]
    Extended,
    /// Symbol description and exchange — [`QuoteItem::reference`]
    Reference,
    /// Regular-session last/net change — [`QuoteItem::regular`]
    Regular,
}

impl QuoteField {
    /// Wire name used in the `fields` query parameter.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Quote => "quote",
            Self::Fundamental => "fundamental",
            Self::Extended => "extended",
            Self::Reference => "reference",
            Self::Regular => "regular",
        }
    }
}

impl std::fmt::Display for QuoteField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Period type for price history requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum PeriodType {
    /// Daily period
    Day,
    /// Monthly period
    Month,
    /// Yearly period
    Year,
    /// Year to date
    Ytd,
}

impl PeriodType {
    /// Wire name used in the `periodType` query parameter.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Month => "month",
            Self::Year => "year",
            Self::Ytd => "ytd",
        }
    }

    /// `period` values Schwab accepts for this period type.
    pub const fn valid_periods(self) -> &'static [i32] {
        match self {
            Self::Day => &[1, 2, 3, 4, 5, 10],
            Self::Month => &[1, 2, 3, 6],
            Self::Year => &[1, 2, 3, 5, 10, 15, 20],
            Self::Ytd => &[1],
        }
    }

    /// `frequencyType` values Schwab accepts for this period type.
    pub const fn valid_frequency_types(self) -> &'static [FrequencyType] {
        match self {
            Self::Day => &[FrequencyType::Minute],
            Self::Month => &[FrequencyType::Daily, FrequencyType::Weekly],
            Self::Year => &[
                FrequencyType::Daily,
                FrequencyType::Weekly,
                FrequencyType::Monthly,
            ],
            Self::Ytd => &[FrequencyType::Daily, FrequencyType::Weekly],
        }
    }

    /// The `frequencyType` Schwab assumes when the request omits it.
    pub const fn default_frequency_type(self) -> FrequencyType {
        match self {
            Self::Day => FrequencyType::Minute,
            Self::Month => FrequencyType::Weekly,
            Self::Year => FrequencyType::Monthly,
            Self::Ytd => FrequencyType::Weekly,
        }
    }
}

impl std::fmt::Display for PeriodType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Frequency type for price history candles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum FrequencyType {
    /// Minute bars
    Minute,
    /// Daily bars
    Daily,
    /// Weekly bars
    Weekly,
    /// Monthly bars
    Monthly,
}

impl FrequencyType {
    /// Wire name used in the `frequencyType` query parameter.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minute => "minute",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
        }
    }

    /// `frequency` values Schwab accepts for this frequency type.
    pub const fn valid_frequencies(self) -> &'static [i32] {
        match self {
            Self::Minute => &[1, 5, 10, 15, 30],
            Self::Daily | Self::Weekly | Self::Monthly => &[1],
        }
    }
}

impl std::fmt::Display for FrequencyType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Option contract type filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum ContractType {
    /// Call options only
    Call,
    /// Put options only
    Put,
    /// Both calls and puts
    All,
}

/// Option strategy type for chain requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum OptionStrategy {
    /// Single leg options
    Single,
    /// Analytical view
    Analytical,
    /// Covered calls/puts
    Covered,
    /// Vertical spreads
    Vertical,
    /// Calendar spreads
    Calendar,
    /// Strangles
    Strangle,
    /// Straddles
    Straddle,
    /// Butterfly spreads
    Butterfly,
    /// Condor spreads
    Condor,
    /// Diagonal spreads
    Diagonal,
    /// Collar strategy
    Collar,
    /// Roll strategy
    Roll,
}

/// Option moneyness range filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum Range {
    /// In the money
    Itm,
    /// Near the money
    Ntm,
    /// Out of the money
    Otm,
    /// Strikes above market
    Sak,
    /// Strikes below market
    Sbk,
    /// Strikes near market
    Snk,
    /// All strikes
    All,
}

/// Expiration month filter for options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum ExpirationMonth {
    /// January
    Jan,
    /// February
    Feb,
    /// March
    Mar,
    /// April
    Apr,
    /// May
    May,
    /// June
    Jun,
    /// July
    Jul,
    /// August
    Aug,
    /// September
    Sep,
    /// October
    Oct,
    /// November
    Nov,
    /// December
    Dec,
    /// All months
    All,
}

/// Sort criteria for market movers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum MoverSort {
    /// Sort by volume
    Volume,
    /// Sort by number of trades
    Trades,
    /// Sort by percent change (gainers)
    PercentChangeUp,
    /// Sort by percent change (losers)
    PercentChangeDown,
}

impl MoverSort {
    /// Wire name used in the `sort` query parameter.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Volume => "VOLUME",
            Self::Trades => "TRADES",
            Self::PercentChangeUp => "PERCENT_CHANGE_UP",
            Self::PercentChangeDown => "PERCENT_CHANGE_DOWN",
        }
    }
}

impl std::fmt::Display for MoverSort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Index or screener universe for `GET /movers/{index}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum MoverIndex {
    /// Dow Jones Industrial Average
    #[serde(rename = "$DJI")]
    Dji,
    /// NASDAQ Composite
    #[serde(rename = "$COMPX")]
    Compx,
    /// S&P 500
    #[serde(rename = "$SPX")]
    Spx,
    /// NYSE-listed equities
    Nyse,
    /// NASDAQ-listed equities
    Nasdaq,
    /// OTC bulletin board
    Otcbb,
    /// Every index
    IndexAll,
    /// Every equity
    EquityAll,
    /// Every option
    OptionAll,
    /// Put options
    OptionPut,
    /// Call options
    OptionCall,
}

impl MoverIndex {
    /// Wire name used as the `{index}` path segment.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dji => "$DJI",
            Self::Compx => "$COMPX",
            Self::Spx => "$SPX",
            Self::Nyse => "NYSE",
            Self::Nasdaq => "NASDAQ",
            Self::Otcbb => "OTCBB",
            Self::IndexAll => "INDEX_ALL",
            Self::EquityAll => "EQUITY_ALL",
            Self::OptionAll => "OPTION_ALL",
            Self::OptionPut => "OPTION_PUT",
            Self::OptionCall => "OPTION_CALL",
        }
    }
}

impl std::fmt::Display for MoverIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Look-back window, in minutes, for `GET /movers/{index}`.
///
/// Serializes as the bare integer Schwab expects (`frequency=5`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema_repr))]
#[serde(into = "u8", try_from = "u8")]
#[repr(u8)]
#[non_exhaustive]
pub enum MoverFrequency {
    /// Schwab's default window
    All = 0,
    OneMinute = 1,
    FiveMinutes = 5,
    TenMinutes = 10,
    ThirtyMinutes = 30,
    SixtyMinutes = 60,
}

impl MoverFrequency {
    /// The window length in minutes as sent on the wire.
    pub const fn as_minutes(self) -> u8 {
        self as u8
    }
}

impl From<MoverFrequency> for u8 {
    fn from(frequency: MoverFrequency) -> Self {
        frequency.as_minutes()
    }
}

impl TryFrom<u8> for MoverFrequency {
    type Error = String;

    fn try_from(minutes: u8) -> Result<Self, Self::Error> {
        Ok(match minutes {
            0 => Self::All,
            1 => Self::OneMinute,
            5 => Self::FiveMinutes,
            10 => Self::TenMinutes,
            30 => Self::ThirtyMinutes,
            60 => Self::SixtyMinutes,
            other => {
                return Err(format!(
                    "frequency {other} is not valid; expected one of 0, 1, 5, 10, 30, 60"
                ));
            }
        })
    }
}

/// Projection type for instrument searches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Projection {
    /// Symbol search
    SymbolSearch,
    /// Symbol regex search
    SymbolRegex,
    /// Description search
    DescSearch,
    /// Description regex search
    DescRegex,
    /// General search
    Search,
    /// Include fundamental data
    Fundamental,
}

impl Projection {
    /// Wire name used in the `projection` query parameter.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SymbolSearch => "symbol-search",
            Self::SymbolRegex => "symbol-regex",
            Self::DescSearch => "desc-search",
            Self::DescRegex => "desc-regex",
            Self::Search => "search",
            Self::Fundamental => "fundamental",
        }
    }
}

impl std::fmt::Display for Projection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Market whose trading hours are requested via `GET /markets`.
///
/// Also the top-level key of [`MarketsHoursResponse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Market {
    Equity,
    Option,
    Bond,
    Future,
    Forex,
}

impl Market {
    /// Wire name used in the `markets` query parameter and `{marketId}` path.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Equity => "equity",
            Self::Option => "option",
            Self::Bond => "bond",
            Self::Future => "future",
            Self::Forex => "forex",
        }
    }
}

impl std::fmt::Display for Market {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Market-data entitlement of the requesting user, for option chains.
///
/// Schwab applies it only to retail tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum Entitlement {
    /// Non-paying professional
    #[serde(rename = "PN")]
    NonPayingPro,
    /// Non-professional
    #[serde(rename = "NP")]
    NonPro,
    /// Paying professional
    #[serde(rename = "PP")]
    PayingPro,
}

/// Contract standardization filter for option chains: standard contracts,
/// non-standard (adjusted after a corporate action) ones, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub enum OptionType {
    /// Standard contracts only
    #[serde(rename = "S")]
    Standard,
    /// Non-standard (adjusted) contracts only
    #[serde(rename = "NS")]
    NonStandard,
    /// Both
    #[serde(rename = "ALL")]
    All,
}

/// Query parameters for `GET /pricehistory`.
///
/// `period`, `frequencyType`, and `frequency` are only valid in specific
/// combinations; [`validate`](Self::validate) checks them against Schwab's
/// documented tables before the request leaves the process.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PriceHistoryParams {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_type: Option<PeriodType>,
    /// Number of `period_type` units; see [`PeriodType::valid_periods`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period: Option<i32>,
    /// Candle granularity; see [`PeriodType::valid_frequency_types`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency_type: Option<FrequencyType>,
    /// Candles per `frequency_type` unit; see [`FrequencyType::valid_frequencies`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency: Option<i32>,
    /// Inclusive start, milliseconds since the Unix epoch. Decodes from
    /// that number or an RFC 3339 time with an offset (a Python `datetime`).
    #[serde(default, deserialize_with = "crate::common::optional_epoch_millis")]
    #[cfg_attr(feature = "schemars", schemars(with = "Option<i64>"))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_date: Option<i64>,
    /// Inclusive end, as `start_date`.
    #[serde(default, deserialize_with = "crate::common::optional_epoch_millis")]
    #[cfg_attr(feature = "schemars", schemars(with = "Option<i64>"))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_date: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub need_extended_hours_data: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub need_previous_close: Option<bool>,
}

impl PriceHistoryParams {
    /// Request with Schwab's defaults for everything but the symbol.
    pub fn new(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            ..Self::default()
        }
    }

    /// Check the request against Schwab's period/frequency tables.
    ///
    /// Only combinations Schwab documents are cross-checked: `period`
    /// against `period_type`, `frequency_type` against `period_type`, and
    /// `frequency` against the explicit or defaulted `frequency_type`.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.symbol.trim().is_empty() {
            return Err(VE::new(K::Missing, Some("symbol"), "symbol is required"));
        }
        if let Some(period) = self.period
            && period <= 0
        {
            return Err(VE::new(
                K::OutOfRange,
                Some("period"),
                "period must be positive",
            ));
        }
        if let Some(frequency) = self.frequency
            && frequency <= 0
        {
            return Err(VE::new(
                K::OutOfRange,
                Some("frequency"),
                "frequency must be positive",
            ));
        }
        if let (Some(period_type), Some(period)) = (self.period_type, self.period)
            && !period_type.valid_periods().contains(&period)
        {
            return Err(VE::new(
                K::OutOfRange,
                Some("period"),
                format!(
                    "period {period} is not valid for periodType {period_type}; expected one of {:?}",
                    period_type.valid_periods()
                ),
            ));
        }
        if let (Some(period_type), Some(frequency_type)) = (self.period_type, self.frequency_type)
            && !period_type
                .valid_frequency_types()
                .contains(&frequency_type)
        {
            return Err(VE::new(
                K::OutOfRange,
                Some("frequencyType"),
                format!(
                    "frequencyType {frequency_type} is not valid for periodType {period_type}; \
                     expected one of {}",
                    join_names(period_type.valid_frequency_types())
                ),
            ));
        }
        let frequency_type = self
            .frequency_type
            .or_else(|| self.period_type.map(PeriodType::default_frequency_type));
        if let (Some(frequency_type), Some(frequency)) = (frequency_type, self.frequency)
            && !frequency_type.valid_frequencies().contains(&frequency)
        {
            return Err(VE::new(
                K::OutOfRange,
                Some("frequency"),
                format!(
                    "frequency {frequency} is not valid for frequencyType {frequency_type}; \
                     expected one of {:?}",
                    frequency_type.valid_frequencies()
                ),
            ));
        }
        if let (Some(start), Some(end)) = (self.start_date, self.end_date)
            && start > end
        {
            return Err(VE::new(
                K::OutOfRange,
                Some("startDate"),
                "startDate must not be after endDate",
            ));
        }
        Ok(())
    }
}

fn join_names(types: &[FrequencyType]) -> String {
    types
        .iter()
        .map(|t| t.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Query parameters for `GET /chains`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct OptionChainParams {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_type: Option<ContractType>,
    /// Number of strikes above and below the at-the-money price (≥ 1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strike_count: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_underlying_quote: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<OptionStrategy>,
    /// Strike interval for spread strategy chains.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strike: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<Range>,
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "Option<crate::common::jiff_schema::DateSchema>")
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_date: Option<Date>,
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "Option<crate::common::jiff_schema::DateSchema>")
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_date: Option<Date>,
    /// Volatility used in `ANALYTICAL` calculations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volatility: Option<f64>,
    /// Underlying price used in `ANALYTICAL` calculations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_price: Option<f64>,
    /// Interest rate used in `ANALYTICAL` calculations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interest_rate: Option<f64>,
    /// Days to expiration used in `ANALYTICAL` calculations (≥ 0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_to_expiration: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exp_month: Option<ExpirationMonth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_type: Option<OptionType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entitlement: Option<Entitlement>,
}

impl OptionChainParams {
    /// Request with Schwab's defaults for everything but the symbol.
    pub fn new(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            ..Self::default()
        }
    }

    /// Check the request against Schwab's documented bounds.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.symbol.trim().is_empty() {
            return Err(VE::new(K::Missing, Some("symbol"), "symbol is required"));
        }
        if self.strike_count.is_some_and(|count| count < 1) {
            return Err(VE::new(
                K::OutOfRange,
                Some("strikeCount"),
                "strikeCount must be at least 1",
            ));
        }
        if self.days_to_expiration.is_some_and(|days| days < 0) {
            return Err(VE::new(
                K::OutOfRange,
                Some("daysToExpiration"),
                "daysToExpiration must not be negative",
            ));
        }
        if let (Some(from), Some(to)) = (self.from_date, self.to_date)
            && from > to
        {
            return Err(VE::new(
                K::OutOfRange,
                Some("fromDate"),
                "fromDate must not be after toDate",
            ));
        }
        for (field, value) in [
            ("interval", self.interval),
            ("strike", self.strike),
            ("volatility", self.volatility),
            ("underlyingPrice", self.underlying_price),
            ("interestRate", self.interest_rate),
        ] {
            if value.is_some_and(|v| !v.is_finite()) {
                return Err(VE::new(
                    K::OutOfRange,
                    Some(field),
                    format!("{field} must be finite"),
                ));
            }
        }
        for (field, value) in [
            ("interval", self.interval),
            ("strike", self.strike),
            ("underlyingPrice", self.underlying_price),
        ] {
            if value.is_some_and(|v| v <= 0.0) {
                return Err(VE::new(
                    K::OutOfRange,
                    Some(field),
                    format!("{field} must be positive"),
                ));
            }
        }
        if self.volatility.is_some_and(|v| v < 0.0) {
            return Err(VE::new(
                K::OutOfRange,
                Some("volatility"),
                "volatility must not be negative",
            ));
        }
        Ok(())
    }
}

/// One error from a Schwab error body (`{"errors":[...]}`).
///
/// Schwab's examples spell `status` as a string for some codes (`"400"`)
/// and a number for others (`401`); both decode.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub struct ApiError {
    #[serde(default, deserialize_with = "crate::common::optional_id")]
    pub id: Option<String>,
    #[serde(default, deserialize_with = "crate::common::optional_id")]
    pub status: Option<String>,
    pub title: Option<String>,
    pub detail: Option<String>,
    #[serde(default, deserialize_with = "crate::common::lenient")]
    pub source: Option<ErrorSource>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl ApiError {
    /// An error with a status, title and detail.
    pub fn new(
        status: Option<String>,
        title: impl Into<String>,
        detail: impl Into<Option<String>>,
    ) -> Self {
        Self {
            status,
            title: Some(title.into()),
            detail: detail.into(),
            ..Self::default()
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.title, &self.detail) {
            (Some(title), Some(detail)) => write!(f, "{title}: {detail}"),
            (Some(title), None) => write!(f, "{title}"),
            (None, Some(detail)) => write!(f, "{detail}"),
            (None, None) => Ok(()),
        }
    }
}

impl std::error::Error for ApiError {}

/// Source location of an API error.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub struct ErrorSource {
    pub pointer: Option<Vec<String>>,
    pub parameter: Option<String>,
    pub header: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Collection of API errors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[non_exhaustive]
pub struct ApiErrors {
    pub errors: Vec<ApiError>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Trading session time window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Session {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Session hours for pre-market, regular, post-market, and outcry sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct SessionHours {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_market: Option<Vec<Session>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regular_market: Option<Vec<Session>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_market: Option<Vec<Session>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcry_market: Option<Vec<Session>>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Market hours for a specific date and product.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct MarketHours {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_open: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_hours: Option<SessionHours>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// A part of the trading day, as the market hours calendar divides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SessionPhase {
    PreMarket,
    Regular,
    PostMarket,
    Closed,
}

/// A session boundary: `phase` begins at `at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTransition {
    pub phase: SessionPhase,
    pub at: Timestamp,
}

impl MarketHours {
    /// The phase in effect at `at`, and this calendar day's next boundary.
    ///
    /// Windows are compared as the instants their RFC 3339 bounds denote, so
    /// the caller's clock and the calendar's offsets need not agree, and a
    /// window that fails to parse is ignored. A day with `isOpen: false` or
    /// no session windows is `Closed` with no transition; so is the time
    /// after the last window, since the next day's calendar is a separate
    /// request.
    pub fn phase_at(&self, at: Timestamp) -> (SessionPhase, Option<SessionTransition>) {
        // Collect valid windows and track which ones are active at each
        // boundary instant so overlapping windows never collapse prematurely
        // to `Closed`. Priority when windows overlap: Regular, PreMarket,
        // PostMarket.
        let mut windows: Vec<(Timestamp, Timestamp, SessionPhase)> = Vec::new();
        let mut boundaries: Vec<Timestamp> = Vec::new();
        if self.is_open != Some(false)
            && let Some(hours) = &self.session_hours
        {
            for (phase, list) in [
                (SessionPhase::Regular, &hours.regular_market),
                (SessionPhase::PreMarket, &hours.pre_market),
                (SessionPhase::PostMarket, &hours.post_market),
            ] {
                for window in list.iter().flatten() {
                    let parse = |bound: &Option<String>| {
                        bound
                            .as_deref()
                            .and_then(|text| crate::common::parse_schwab_time(text).ok())
                    };
                    if let (Some(start), Some(end)) = (parse(&window.start), parse(&window.end))
                        && start < end
                    {
                        windows.push((start, end, phase));
                        boundaries.push(start);
                        boundaries.push(end);
                    }
                }
            }
        }
        boundaries.sort();
        boundaries.dedup();
        let mut timeline: Vec<(Timestamp, SessionPhase)> = Vec::new();
        for boundary in boundaries {
            let active = [
                SessionPhase::Regular,
                SessionPhase::PreMarket,
                SessionPhase::PostMarket,
            ]
            .into_iter()
            .find(|candidate| {
                windows.iter().any(|(start, end, phase)| {
                    *phase == *candidate && *start <= boundary && boundary < *end
                })
            })
            .unwrap_or(SessionPhase::Closed);
            if timeline.last().is_some_and(|(_, prev)| *prev == active) {
                continue;
            }
            if timeline.is_empty() && active == SessionPhase::Closed {
                continue;
            }
            timeline.push((boundary, active));
        }
        let phase = timeline
            .iter()
            .rev()
            .find(|(start, _)| *start <= at)
            .map_or(SessionPhase::Closed, |(_, phase)| *phase);
        let next = timeline
            .iter()
            .find(|(start, _)| *start > at)
            .map(|(at, phase)| SessionTransition {
                phase: *phase,
                at: *at,
            });
        (phase, next)
    }
}

/// Map of market type (e.g. `equity`) to product code (e.g. `EQ`) to hours.
///
/// Schwab nests market hours two levels deep:
/// `{"equity": {"EQ": {"date": ..., "sessionHours": ...}}}`.
pub type MarketsHoursResponse = HashMap<String, HashMap<String, MarketHours>>;

/// The equity product's hours in a market hours response.
///
/// Schwab keys a trading day by product code (`EQ`) and a closed day by the
/// market name (`equity`), so either spelling is accepted.
pub fn equity_hours(response: &MarketsHoursResponse) -> Option<&MarketHours> {
    let market = response.get(Market::Equity.as_str())?;
    market
        .get("EQ")
        .or_else(|| market.get(Market::Equity.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use jiff::tz::TimeZone;

    #[test]
    fn quote_extended_and_option_contract_decode_new_and_legacy_fields() {
        let ext: QuoteExtended = serde_json::from_value(serde_json::json!({
            "askPrice": 150.2, "askSize": 10, "bidPrice": 150.1, "bidSize": 5,
            "lastPrice": 150.15, "lastSize": 2, "mark": 150.15, "tradeTime": 1700000000,
            "extendedPrice": 150.15, "extendedChange": 0.5,
            "extendedChangePercent": 0.33, "extendedPriceTime": 1700000001
        }))
        .unwrap();
        assert_eq!(ext.ask_price, Some(150.2));
        assert_eq!(ext.bid_size, Some(5));
        assert_eq!(ext.last_price, Some(150.15));
        assert_eq!(ext.mark, Some(150.15));
        assert_eq!(ext.extended_price, Some(150.15));
        assert_eq!(ext.extended_price_time, Some(1700000001));

        let contract: OptionContract = serde_json::from_value(serde_json::json!({
            "putCall": "CALL", "symbol": "AAPL  260116C00200000",
            "isDivident": false, "nonStandard": true, "pennyPilot": true, "mini": false,
            "intrinsicValue": 1.25, "extrinsicValue": 2.5, "optionRoot": "AAPL",
            "percentChange": 3.2, "markChange": 0.1, "markPercentChange": 2.7,
            "exerciseType": "A", "deliverableNote": "100 shares"
        }))
        .unwrap();
        assert_eq!(contract.is_divident, Some(false));
        assert_eq!(contract.non_standard, Some(true));
        assert_eq!(contract.penny_pilot, Some(true));
        assert_eq!(contract.mini, Some(false));
        assert_eq!(contract.intrinsic_value, Some(1.25));
        assert_eq!(contract.extrinsic_value, Some(2.5));
        assert_eq!(contract.option_root.as_deref(), Some("AAPL"));
        assert_eq!(contract.exercise_type.as_deref(), Some("A"));
        assert_eq!(contract.deliverable_note.as_deref(), Some("100 shares"));
        assert_eq!(contract.strike_price, 0.0);
        assert_eq!(contract.expiration_date, "");
    }

    #[test]
    fn market_hours_overlapping_windows_stay_active() {
        let hours: MarketHours = serde_json::from_value(serde_json::json!({
            "isOpen": true,
            "sessionHours": {
                "preMarket": [{"start": "2026-01-05T09:00:00Z", "end": "2026-01-05T15:00:00Z"}],
                "regularMarket": [{"start": "2026-01-05T14:30:00Z", "end": "2026-01-05T21:00:00Z"}],
                "postMarket": [{"start": "2026-01-05T20:30:00Z", "end": "2026-01-05T23:00:00Z"}],
                "outcryMarket": [{"start": "2026-01-05T14:30:00Z", "end": "2026-01-05T21:00:00Z"}]
            }
        }))
        .unwrap();
        assert!(
            hours
                .session_hours
                .as_ref()
                .and_then(|s| s.outcry_market.as_ref())
                .is_some()
        );
        let at = |h, m| {
            date(2026, 1, 5)
                .at(h, m, 0, 0)
                .to_zoned_datetime(TimeZone::UTC)
                .unwrap()
                .timestamp()
        };
        // Pre-market ends at 15:00 while regular (14:30-21:00) is still active.
        assert_eq!(hours.phase_at(at(15, 0)).0, SessionPhase::Regular);
        assert_eq!(hours.phase_at(at(16, 0)).0, SessionPhase::Regular);
        // Post-market overlaps regular at 20:30; regular wins until 21:00.
        assert_eq!(hours.phase_at(at(20, 45)).0, SessionPhase::Regular);
        assert_eq!(hours.phase_at(at(21, 0)).0, SessionPhase::PostMarket);
        assert_eq!(hours.phase_at(at(23, 0)).0, SessionPhase::Closed);
    }

    #[test]
    fn option_chain_params_validate_positive_and_non_negative_bounds() {
        let mut p = OptionChainParams::new("AAPL");
        p.interval = Some(0.0);
        assert_eq!(p.validate().unwrap_err().field(), Some("interval"));
        p.interval = Some(2.5);
        p.strike = Some(-1.0);
        assert_eq!(p.validate().unwrap_err().field(), Some("strike"));
        p.strike = Some(150.0);
        p.underlying_price = Some(0.0);
        assert_eq!(p.validate().unwrap_err().field(), Some("underlyingPrice"));
        p.underlying_price = Some(150.0);
        p.volatility = Some(-0.1);
        assert_eq!(p.validate().unwrap_err().field(), Some("volatility"));
        p.volatility = Some(0.0);
        p.interest_rate = Some(-0.5);
        p.validate().unwrap();
    }

    #[test]
    fn api_error_display_omits_leading_colon_without_title() {
        let err = ApiError {
            title: None,
            detail: Some("bad request".into()),
            ..Default::default()
        };
        assert_eq!(err.to_string(), "bad request");
        assert_eq!(
            ApiError::new(None, "Title", Some("detail".into())).to_string(),
            "Title: detail"
        );
        assert_eq!(
            ApiError::new(None, "OnlyTitle", None).to_string(),
            "OnlyTitle"
        );
        assert_eq!(ApiError::default().to_string(), "");
    }

    #[test]
    fn option_chain_decodes_non_finite_strings_integral_floats_and_nulls_without_dom() {
        let raw = r#"{
            "symbol": null,
            "interval": "NaN",
            "numberOfContracts": 12.0,
            "underlyingPrice": "Infinity",
            "interestRate": "-Infinity",
            "volatility": "+Infinity",
            "daysToExpiration": null,
            "underlying": {
                "bid": "NaN",
                "ask": 200.5,
                "bidSize": 5.0,
                "askSize": null,
                "quoteTime": 1700000000000.0
            },
            "callExpDateMap": {
                "2026-01-16:10": {
                    "200.0": [{
                        "putCall": "CALL",
                        "symbol": "AAPL  260116C00200000",
                        "bid": "NaN",
                        "ask": "Infinity",
                        "last": "-Infinity",
                        "mark": null,
                        "volatility": "NaN",
                        "theoreticalOptionValue": "Infinity",
                        "theoreticalVolatility": "-Infinity",
                        "bidSize": 3.0,
                        "askSize": 4.0,
                        "lastSize": 1.0,
                        "totalVolume": 9007199254740992.0,
                        "openInterest": 250.0,
                        "daysToExpiration": 10.0,
                        "tradeTimeInLong": 1700000000000.0,
                        "quoteTimeInLong": null,
                        "lastTradingDay": 1768597200000.0,
                        "strikePrice": null,
                        "expirationDate": 1768597200000,
                        "delta": "NaN",
                        "gamma": "Infinity",
                        "theta": "-Infinity",
                        "vega": null,
                        "rho": 0.05
                    }]
                }
            }
        }"#;
        let chain: OptionChainResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(chain.symbol, "");
        assert_eq!(chain.interval, None);
        assert_eq!(chain.number_of_contracts, Some(12));
        assert_eq!(chain.underlying_price, None);
        assert_eq!(chain.interest_rate, None);
        assert_eq!(chain.volatility, None);
        assert_eq!(chain.days_to_expiration, None);
        let underlying = chain.underlying.unwrap();
        assert_eq!(underlying.bid, None);
        assert_eq!(underlying.ask, Some(200.5));
        assert_eq!(underlying.bid_size, Some(5));
        assert_eq!(underlying.ask_size, None);
        assert_eq!(underlying.quote_time, Some(1_700_000_000_000));
        let contract = &chain.call_exp_date_map.unwrap()["2026-01-16:10"]["200.0"][0];
        assert_eq!(contract.bid, None);
        assert_eq!(contract.ask, None);
        assert_eq!(contract.last, None);
        assert_eq!(contract.mark, None);
        assert_eq!(contract.volatility, None);
        assert_eq!(contract.theoretical_option_value, None);
        assert_eq!(contract.theoretical_volatility, None);
        assert_eq!(contract.bid_size, Some(3));
        assert_eq!(contract.ask_size, Some(4));
        assert_eq!(contract.last_size, Some(1));
        assert_eq!(contract.total_volume, Some(9_007_199_254_740_992));
        assert_eq!(contract.open_interest, Some(250));
        assert_eq!(contract.days_to_expiration, Some(10));
        assert_eq!(contract.trade_time_in_long, Some(1_700_000_000_000));
        assert_eq!(contract.quote_time_in_long, None);
        assert_eq!(contract.last_trading_day, Some(1_768_597_200_000));
        assert_eq!(contract.strike_price, 0.0);
        assert!(contract.expiration_date.starts_with("2026-01-16T"));
        assert_eq!(contract.greeks.delta, None);
        assert_eq!(contract.greeks.gamma, None);
        assert_eq!(contract.greeks.theta, None);
        assert_eq!(contract.greeks.vega, None);
        assert_eq!(contract.greeks.rho, Some(0.05));

        // Rejects non-integral floats, out-of-range floats, i32 overflow, and bogus strings.
        assert!(
            serde_json::from_str::<OptionContract>(
                r#"{"putCall":"CALL","symbol":"X","openInterest":12.5}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<OptionContract>(
                r#"{"putCall":"CALL","symbol":"X","totalVolume":1e20}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<OptionContract>(
                r#"{"putCall":"CALL","symbol":"X","openInterest":3000000000.0}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<OptionContract>(
                r#"{"putCall":"CALL","symbol":"X","bid":"not-a-number"}"#
            )
            .is_err()
        );

        let quote: QuoteQuote = serde_json::from_str(
            r#"{"askSize":2.0,"bidSize":4.0,"lastSize":1.0,"totalVolume":1000.0,"shortInterest":50.0}"#
        ).unwrap();
        assert_eq!(quote.ask_size, Some(2));
        assert_eq!(quote.bid_size, Some(4));
        assert_eq!(quote.last_size, Some(1));
        assert_eq!(quote.total_volume, Some(1000));
        assert_eq!(quote.short_interest, Some(50));

        let ext: QuoteExtended = serde_json::from_str(
            r#"{"askSize":2.0,"bidSize":null,"lastSize":3.0,"totalVolume":500.0}"#,
        )
        .unwrap();
        assert_eq!(ext.ask_size, Some(2));
        assert_eq!(ext.bid_size, None);
        assert_eq!(ext.last_size, Some(3));
        assert_eq!(ext.total_volume, Some(500));

        // Null expirationDate and strikePrice default safely.
        let nulled: OptionContract = serde_json::from_str(
            r#"{"putCall":"PUT","symbol":"X","expirationDate":null,"strikePrice":"NaN"}"#,
        )
        .unwrap();
        assert_eq!(nulled.expiration_date, "");
        assert_eq!(nulled.strike_price, 0.0);
    }

    #[test]
    fn response_wrappers_default_when_fields_are_missing_or_null() {
        for raw in [r#"{}"#, r#"{"screeners":null}"#] {
            let m: MoversResponse = serde_json::from_str(raw).unwrap();
            assert!(m.screeners.is_empty());
        }
        for raw in [
            r#"{"symbol":"AAPL"}"#,
            r#"{"symbol":"AAPL","empty":null,"candles":null}"#,
        ] {
            let h: PriceHistoryResponse = serde_json::from_str(raw).unwrap();
            assert!(!h.empty);
            assert!(h.candles.is_empty());
        }
        for raw in [r#"{}"#, r#"{"expirationList":null}"#] {
            let e: ExpirationChainResponse = serde_json::from_str(raw).unwrap();
            assert!(e.expirations.is_empty());
        }
        for raw in [r#"{}"#, r#"{"instruments":null}"#] {
            let i: InstrumentsResponse = serde_json::from_str(raw).unwrap();
            assert!(i.instruments.is_empty());
        }
        let chain: OptionChainResponse = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(chain.symbol, "");
    }

    #[test]
    fn price_history_rejects_non_positive_period_and_frequency_without_parent_type() {
        for bad in [0, -1] {
            let p = PriceHistoryParams {
                period: Some(bad),
                ..PriceHistoryParams::new("AAPL")
            };
            let err = p.validate().unwrap_err();
            assert_eq!(err.kind(), K::OutOfRange);
            assert_eq!(err.field(), Some("period"));

            let p = PriceHistoryParams {
                frequency: Some(bad),
                ..PriceHistoryParams::new("AAPL")
            };
            let err = p.validate().unwrap_err();
            assert_eq!(err.kind(), K::OutOfRange);
            assert_eq!(err.field(), Some("frequency"));
        }
    }

    #[test]
    fn market_hours_phase_at_accepts_compact_schwab_offsets() {
        let hours: MarketHours = serde_json::from_value(serde_json::json!({
            "isOpen": true,
            "sessionHours": {
                "regularMarket": [{
                    "start": "2026-01-05T09:30:00-0500",
                    "end": "2026-01-05T16:00:00-0500"
                }]
            }
        }))
        .unwrap();
        let inside = crate::common::parse_schwab_time("2026-01-05T15:00:00+0000").unwrap();
        let after = crate::common::parse_schwab_time("2026-01-05T21:00:00+0000").unwrap();
        assert_eq!(hours.phase_at(inside).0, SessionPhase::Regular);
        assert_eq!(hours.phase_at(after).0, SessionPhase::Closed);
    }
}
