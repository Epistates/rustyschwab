//! Common types shared across multiple API modules.
//!
//! This module contains shared enumerations and structures used throughout
//! the Schwab API, including:
//!
//! - Asset types: [`AssetType`] on the Trader API
//!   (positions, order legs, transactions) and
//!   [`AssetMainType`] on Market Data
//! - [`AccountsInstrument`], the
//!   instrument shape positions and order legs share
//! - [`schwab_timestamp`], the one
//!   timestamp spelling the Trader API's time-window query parameters accept
//! - Response headers
//! - Pagination info

use jiff::Timestamp;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ResponseHeaders {
    #[serde(rename = "Schwab-Client-CorrelId")]
    pub schwab_client_correlid: Option<String>,
    #[serde(rename = "Schwab-Resource-Version")]
    pub schwab_resource_version: Option<String>,
}

/// Instrument class as the Trader API spells `assetType` on positions,
/// order legs, and transaction items.
///
/// This is the spec's complete `assetType` enumeration; the per-instrument
/// base schemas list only the first eight, and the remaining three appear
/// in transaction instruments. See [`Wire`] for `Unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum AssetType {
    Equity,
    Option,
    Index,
    MutualFund,
    CashEquivalent,
    FixedIncome,
    Currency,
    CollectiveInvestment,
    Future,
    Forex,
    Product,
    #[default]
    #[serde(other)]
    #[cfg_attr(feature = "schemars", schemars(skip))]
    Unknown,
}

/// An enum that appears on both requests and broker responses.
///
/// Responses decode a value this release does not know as `Unknown`, so one
/// new spelling from Schwab cannot fail a whole order list or account. A
/// request can never carry `Unknown`: the variant is absent from the JSON
/// schemas, and [`OrderRequest::validate`](crate::trading::OrderRequest::validate)
/// and the other request validators reject it.
pub trait Wire {
    /// Whether this is the `Unknown` catch-all rather than a value Schwab
    /// documents.
    fn is_unknown(&self) -> bool;
}

/// Implements [`Wire`] for enums whose catch-all variant is `Unknown`.
macro_rules! wire_enum {
    ($($ty:ty),+ $(,)?) => {$(
        impl $crate::common::Wire for $ty {
            fn is_unknown(&self) -> bool {
                matches!(self, Self::Unknown)
            }
        }
    )+};
}
pub(crate) use wire_enum;

wire_enum!(AssetType);

/// Reject `Unknown` in a request field, naming the field.
pub(crate) fn known<T: Wire>(
    field: &str,
    value: Option<&T>,
) -> Result<(), crate::validation::ValidationError> {
    match value {
        Some(v) if v.is_unknown() => Err(crate::validation::ValidationError::new(
            crate::validation::ValidationErrorKind::Unsupported,
            Some(field),
            format!("{field} is not a value Schwab accepts"),
        )),
        _ => Ok(()),
    }
}

/// Instrument class as Market Data spells `assetMainType` on quotes and
/// stream envelopes and `assetType` on instruments. A different value set
/// from the Trader API's [`AssetType`].
///
/// `Unknown` is both Schwab's own `UNKNOWN` and any value added after this
/// release, so decoding never fails on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum AssetMainType {
    Bond,
    Equity,
    Etf,
    Extended,
    Forex,
    Future,
    FutureOption,
    Fundamental,
    Index,
    Indicator,
    MutualFund,
    Option,
    #[serde(other)]
    Unknown,
}

/// The instrument on a position or an order leg (`AccountsInstrument` in
/// the Trader API spec).
///
/// The fields Schwab documents for every asset type are typed, plus the
/// option and fixed-income extensions; anything else lands in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
// A position or leg Schwab sends without a field must not fail the list.
#[serde(rename_all = "camelCase", default)]
#[non_exhaustive]
pub struct AccountsInstrument {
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
    /// Subtype whose value set depends on `asset_type` (`SWEEP_VEHICLE`
    /// for cash equivalents, `VANILLA` for options, …).
    #[serde(rename = "type")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,
    /// Options only. `None` when Schwab reports `UNKNOWN`.
    #[serde(default, deserialize_with = "lenient")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub put_call: Option<PutCall>,
    /// Options only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_symbol: Option<String>,
    /// Options only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_multiplier: Option<i64>,
    /// Fixed income only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maturity_date: Option<String>,
    /// Fixed income only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub factor: Option<f64>,
    /// Fixed income only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_rate: Option<f64>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Instrument subclass as Market Data spells `assetSubType` beside
/// [`AssetMainType`]: the equity subtypes (`COE` common stock, `PRF`
/// preferred, `ADR`/`GDR` depositary receipts, `CEF`, `ETF`, `ETN`, `UIT`,
/// `WAR` warrant, `RGT` right) and the mutual-fund ones (`OEF`, `CEF`,
/// `MMF`). Values outside the list decode as `Unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum AssetSubType {
    Adr,
    Cef,
    Coe,
    Etf,
    Etn,
    Gdr,
    Mmf,
    Oef,
    Prf,
    Rgt,
    Uit,
    War,
    #[serde(other)]
    Unknown,
}

/// Option contract right, as Schwab spells it in `putCall` fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PutCall {
    Put,
    Call,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct PageInfo {
    pub page_size: i32,
    pub page_number: i32,
    pub total_pages: i32,
    pub total_items: i32,
}

/// Rewrite every float in `value` that holds an exact integer (`100.0`) as
/// that integer, so it decodes into an integer field; other numbers are
/// untouched (an integer still decodes into a float field). Only values
/// within ±2^53, where a float is exact, are rewritten.
pub fn normalize_integral_numbers(value: &mut serde_json::Value) {
    use serde_json::Value;
    const EXACT: f64 = 9_007_199_254_740_992.0;
    match value {
        Value::Number(number) if number.is_f64() => {
            if let Some(float) = number.as_f64()
                && float.fract() == 0.0
                && float.abs() <= EXACT
            {
                *value = Value::from(float as i64);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_integral_numbers),
        Value::Object(fields) => fields.values_mut().for_each(normalize_integral_numbers),
        _ => {}
    }
}

/// Broker identifiers may be JSON integers or strings. Normalize losslessly.
pub fn optional_id<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(de)?;
    match value {
        None => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s)),
        Some(serde_json::Value::Number(n)) if n.is_u64() || n.is_i64() => Ok(Some(n.to_string())),
        _ => Err(serde::de::Error::custom(
            "Expected an integer or string identifier",
        )),
    }
}

/// A time as milliseconds since the Unix epoch, from that number or an
/// RFC 3339 string with an offset. A naive time is refused: which day it
/// names depends on a zone it does not carry.
pub fn optional_epoch_millis<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<i64>, D::Error> {
    match Option::<serde_json::Value>::deserialize(de)? {
        None => Ok(None),
        Some(serde_json::Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("Expected whole epoch milliseconds")),
        Some(serde_json::Value::String(s)) => s
            .parse::<Timestamp>()
            .map(|at| Some(at.as_millisecond()))
            .map_err(|_| {
                serde::de::Error::custom(
                    "Expected epoch milliseconds or an RFC 3339 time with an offset",
                )
            }),
        Some(_) => Err(serde::de::Error::custom(
            "Expected epoch milliseconds or an RFC 3339 time",
        )),
    }
}

/// [`optional_id`] for a field that must be present.
pub fn id<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    optional_id(de)?.ok_or_else(|| serde::de::Error::custom("Expected an identifier, got null"))
}

/// Decode an optional enum on a broker response, reading values outside
/// the enum (Schwab's `UNKNOWN`, or a value added after this release) as
/// `None` instead of failing the whole payload. Pair with
/// `#[serde(default)]` so a missing field is `None` too.
pub fn lenient<'de, D, T>(de: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Option::<serde_json::Value>::deserialize(de)?;
    Ok(value.and_then(|v| serde_json::from_value(v).ok()))
}

const EXACT_F64_INT: f64 = 9_007_199_254_740_992.0;

fn is_non_finite_float_str(s: &str) -> bool {
    s.eq_ignore_ascii_case("nan")
        || s.eq_ignore_ascii_case("infinity")
        || s.eq_ignore_ascii_case("-infinity")
        || s.eq_ignore_ascii_case("+infinity")
}

/// Zero-allocation lenient `Option<f64>` deserializer accepting JSON numbers,
/// `null`, and `"NaN"`/`"Infinity"`/`"-Infinity"`/`"+Infinity"` strings
/// (mapping non-finite numbers, those strings, and `null` to `None`).
pub(crate) fn lenient_opt_f64<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<f64>, D::Error> {
    use serde::de::{self, Visitor};
    use std::fmt;

    struct LenientF64;

    impl Visitor<'_> for LenientF64 {
        type Value = Option<f64>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a number, null, or \"NaN\"/\"Infinity\"/\"-Infinity\"")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v as f64))
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v as f64))
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Ok(v.is_finite().then_some(v))
        }

        fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
            if is_non_finite_float_str(s) {
                Ok(None)
            } else {
                Err(E::invalid_value(de::Unexpected::Str(s), &self))
            }
        }
    }

    de.deserialize_any(LenientF64)
}

/// Zero-allocation lenient `f64` deserializer mapping `null` and non-finite
/// values/strings to `0.0`.
pub(crate) fn lenient_f64_or_default<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<f64, D::Error> {
    Ok(lenient_opt_f64(de)?.unwrap_or(0.0))
}

/// Zero-allocation `Option<i64>` deserializer accepting JSON integers, exact
/// integral `f64` values within `±2^53`, and `null` (`None`).
pub(crate) fn integral_opt_i64<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<i64>, D::Error> {
    use serde::de::{self, Visitor};
    use std::fmt;

    struct IntegralI64;

    impl Visitor<'_> for IntegralI64 {
        type Value = Option<i64>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an integer, an exact integral float within +-2^53, or null")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            i64::try_from(v)
                .map(Some)
                .map_err(|_| E::invalid_value(de::Unexpected::Unsigned(v), &self))
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            if v.is_finite() && v.fract() == 0.0 && v.abs() <= EXACT_F64_INT {
                Ok(Some(v as i64))
            } else {
                Err(E::invalid_value(de::Unexpected::Float(v), &self))
            }
        }
    }

    de.deserialize_any(IntegralI64)
}

/// Zero-allocation `i64` deserializer accepting JSON integers, exact integral
/// `f64` values within `±2^53`, and `null` (`0`).
pub(crate) fn integral_i64_or_default<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<i64, D::Error> {
    Ok(integral_opt_i64(de)?.unwrap_or(0))
}

/// Zero-allocation `Option<i32>` deserializer accepting JSON integers, exact
/// integral `f64` values within `±2^53` that fit in `i32`, and `null` (`None`).
pub(crate) fn integral_opt_i32<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<i32>, D::Error> {
    match integral_opt_i64(de)? {
        None => Ok(None),
        Some(n) => i32::try_from(n)
            .map(Some)
            .map_err(|_| serde::de::Error::custom(format!("integer {n} out of i32 range"))),
    }
}

/// Deserialize `T`, mapping explicit JSON `null` to `T::default()`.
pub(crate) fn null_or_default<'de, D, T>(de: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(de)?.unwrap_or_default())
}

/// Deserialize a request decimal exactly.
///
/// Accepts a plain decimal string (`"150.25"`) or a JSON integer. A JSON
/// fraction is accepted as its shortest round-trip spelling, but it may
/// already have lost precision in the parser, so callers should send
/// strings. Rejected rather than reinterpreted: digit separators (`"1_000"`,
/// which `rust_decimal` would read as 1000), surrounding whitespace, exponent
/// notation, and more digits than a `Decimal` holds (which it would round).
pub mod exact_decimal {
    use rust_decimal::Decimal;
    use serde::de::{self, Deserializer, Visitor};
    use std::fmt;

    pub fn parse(s: &str) -> Result<Decimal, String> {
        let plain = !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_digit() || b == b'.' || b == b'-' || b == b'+');
        if !plain {
            return Err(format!("{s:?} is not a plain decimal number"));
        }
        Decimal::from_str_exact(s).map_err(|e| format!("{s:?} is not an exact decimal: {e}"))
    }

    struct Exact;

    impl Visitor<'_> for Exact {
        type Value = Decimal;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a decimal number as a string, such as \"150.25\"")
        }

        fn visit_str<E: de::Error>(self, s: &str) -> Result<Decimal, E> {
            parse(s).map_err(E::custom)
        }

        fn visit_i64<E: de::Error>(self, n: i64) -> Result<Decimal, E> {
            Ok(Decimal::from(n))
        }

        fn visit_u64<E: de::Error>(self, n: u64) -> Result<Decimal, E> {
            Ok(Decimal::from(n))
        }

        fn visit_f64<E: de::Error>(self, n: f64) -> Result<Decimal, E> {
            if !n.is_finite() {
                return Err(E::custom("decimal must be finite"));
            }
            // `{}` on f64 is the shortest round-trip spelling, never exponent form.
            parse(&n.to_string()).map_err(E::custom)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Decimal, D::Error> {
        de.deserialize_any(Exact)
    }

    /// Serialize as a JSON number, the form Schwab's order examples always
    /// use for `quantity` (prices appear as strings as well, so they stay
    /// strings). Whole values go out as integers; a value the shortest
    /// float spelling would not carry exactly is refused.
    pub fn serialize_number<S: serde::Serializer>(
        value: &Decimal,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        use rust_decimal::prelude::ToPrimitive;
        use serde::ser::Error;
        if value.fract().is_zero()
            && let Some(n) = value.to_i64()
        {
            return s.serialize_i64(n);
        }
        match value.to_f64() {
            Some(n) if parse(&n.to_string()).is_ok_and(|back| back == *value) => s.serialize_f64(n),
            _ => Err(S::Error::custom(format!(
                "{value} has more precision than a JSON number carries"
            ))),
        }
    }

    /// Serialize as an exact decimal string (`"150.25"`), the form the SDK
    /// sends prices in. Explicit, so a dependency enabling rust_decimal's
    /// `serde-float` feature cannot turn prices into floats (and change
    /// every intent digest over them).
    pub fn serialize_string<S: serde::Serializer>(
        value: &Decimal,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_str(value)
    }

    /// The same rules for an optional field; pair with `#[serde(default)]`.
    pub mod option {
        use rust_decimal::Decimal;
        use serde::{Deserialize, Deserializer, Serializer};

        pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Decimal>, D::Error> {
            #[derive(Deserialize)]
            struct Wrap(#[serde(deserialize_with = "super::deserialize")] Decimal);
            Ok(Option::<Wrap>::deserialize(de)?.map(|Wrap(d)| d))
        }

        pub fn serialize_number<S: Serializer>(
            value: &Option<Decimal>,
            s: S,
        ) -> Result<S::Ok, S::Error> {
            match value {
                Some(value) => super::serialize_number(value, s),
                None => s.serialize_none(),
            }
        }

        pub fn serialize_string<S: Serializer>(
            value: &Option<Decimal>,
            s: S,
        ) -> Result<S::Ok, S::Error> {
            match value {
                Some(value) => super::serialize_string(value, s),
                None => s.serialize_none(),
            }
        }
    }
}

/// JSON schema for a request decimal: a string of digits with an optional
/// fraction, the only spelling [`exact_decimal`] guarantees is exact.
#[cfg(feature = "schemars")]
#[derive(Debug)]
pub struct DecimalString;

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for DecimalString {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "DecimalString".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "pattern": "^[0-9]+(\\.[0-9]+)?$",
            "description": "Exact decimal as a string, e.g. \"150.25\"; never a JSON number."
        })
    }
}

/// JSON schema for an order quantity: Schwab's wire form is a JSON number
/// ([`exact_decimal::serialize_number`]), and a decimal string reads the same.
#[cfg(feature = "schemars")]
#[derive(Debug)]
pub struct QuantityNumber;

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for QuantityNumber {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "QuantityNumber".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": ["number", "string"],
            "pattern": "^[0-9]+(\\.[0-9]+)?$",
            "description": "Shares, contracts or fund units: a JSON number such as 10, \
                            or a decimal string such as \"10\"."
        })
    }
}

/// JSON schemas for `jiff` date/time types (`schemars` 1.2.3 has no `jiff1` feature yet).
#[cfg(feature = "schemars")]
pub(crate) mod jiff_schema {
    use std::borrow::Cow;

    #[derive(Debug)]
    pub struct TimestampSchema;

    impl schemars::JsonSchema for TimestampSchema {
        fn schema_name() -> Cow<'static, str> {
            "Timestamp".into()
        }

        fn inline_schema() -> bool {
            true
        }

        fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
            schemars::json_schema!({
                "type": "string",
                "format": "date-time"
            })
        }
    }

    #[derive(Debug)]
    pub struct DateSchema;

    impl schemars::JsonSchema for DateSchema {
        fn schema_name() -> Cow<'static, str> {
            "Date".into()
        }

        fn inline_schema() -> bool {
            true
        }

        fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
            schemars::json_schema!({
                "type": "string",
                "format": "date"
            })
        }
    }
}

/// Format a timestamp for the Trader API's time-window query parameters
/// (`fromEnteredTime`, `toEnteredTime`, `startDate`, `endDate`).
///
/// Schwab documents exactly one shape, `yyyy-MM-dd'T'HH:mm:ss.SSSZ`: UTC,
/// a literal `Z`, and exactly three fractional digits. RFC 3339 spellings
/// that omit the fraction or carry more digits are not the documented form,
/// so the crate never emits them.
///
/// ```
/// use rustyschwab_types::common::schwab_timestamp;
/// use rustyschwab_types::jiff::civil::date;
/// use rustyschwab_types::jiff::tz::TimeZone;
///
/// let at = date(2025, 1, 15).at(9, 30, 0, 0).to_zoned_datetime(TimeZone::UTC).unwrap().timestamp();
/// assert_eq!(schwab_timestamp(at), "2025-01-15T09:30:00.000Z");
/// ```
pub fn schwab_timestamp(at: Timestamp) -> String {
    let dt = at.to_zoned_datetime(jiff::tz::TimeZone::UTC).datetime();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.subsec_nanosecond() / 1_000_000,
    )
}

/// Parse a time as Schwab reports it on orders and transactions
/// (`2025-01-15T14:31:22+0000`, with or without a fraction), or as RFC 3339.
pub fn parse_schwab_time(text: &str) -> Result<Timestamp, jiff::Error> {
    let bytes = text.as_bytes();
    if bytes.len() >= 5
        && matches!(bytes[bytes.len() - 5], b'+' | b'-')
        && bytes[bytes.len() - 4..].iter().all(u8::is_ascii_digit)
    {
        let mut normalized = String::with_capacity(text.len() + 1);
        let split = text.len() - 2;
        normalized.push_str(&text[..split]);
        normalized.push(':');
        normalized.push_str(&text[split..]);
        normalized.parse::<Timestamp>()
    } else {
        text.parse::<Timestamp>()
    }
}

/// `serialize_with` adapter for [`schwab_timestamp`].
pub(crate) fn serialize_timestamp<S: serde::Serializer>(
    at: &Timestamp,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&schwab_timestamp(*at))
}

/// [`serialize_timestamp`] for an optional field.
pub(crate) fn serialize_optional_timestamp<S: serde::Serializer>(
    at: &Option<Timestamp>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match at {
        Some(at) => serialize_timestamp(at, serializer),
        None => serializer.serialize_none(),
    }
}

/// Deserialize an optional timestamp using [`parse_schwab_time`], accepting
/// both Schwab's `+0000` spelling and RFC 3339.
pub(crate) fn deserialize_optional_timestamp<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Timestamp>, D::Error> {
    let text = Option::<String>::deserialize(deserializer)?;
    text.map(|t| parse_schwab_time(&t).map_err(serde::de::Error::custom))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schwab_timestamp_and_parse_cover_compact_offsets_rfc3339_and_pre_epoch() {
        let base: Timestamp = "2025-01-15T14:31:22Z".parse().unwrap();
        assert_eq!(parse_schwab_time("2025-01-15T14:31:22+0000").unwrap(), base);
        assert_eq!(parse_schwab_time("2025-01-15T09:31:22-0500").unwrap(), base);
        assert_eq!(
            parse_schwab_time("2025-01-15T09:31:22-05:00").unwrap(),
            base
        );
        assert_eq!(parse_schwab_time("2025-01-15T14:31:22Z").unwrap(), base);

        let with_ms = parse_schwab_time("2025-01-15T14:31:22.123+0000").unwrap();
        assert_eq!(schwab_timestamp(with_ms), "2025-01-15T14:31:22.123Z");

        let with_us = parse_schwab_time("2025-01-15T14:31:22.123456Z").unwrap();
        assert_eq!(schwab_timestamp(with_us), "2025-01-15T14:31:22.123Z");

        let pre_epoch = parse_schwab_time("1969-12-31T23:59:59.250Z").unwrap();
        assert_eq!(schwab_timestamp(pre_epoch), "1969-12-31T23:59:59.250Z");
        assert_eq!(
            parse_schwab_time("1969-12-31T23:59:59.250+0000").unwrap(),
            pre_epoch
        );

        assert!(parse_schwab_time("2025-01-15T14:31:22").is_err());
        assert!(parse_schwab_time("not-a-timestamp").is_err());
    }
}
