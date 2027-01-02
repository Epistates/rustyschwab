//! Read-only Schwab REST feed and broker-supplied regular-session calendar.
//! Polling does not model every exchange tick. Each side must carry a fresh
//! timestamp; old snapshots cannot replenish simulated liquidity.
use super::{PaperBroker, PaperClockMode, PaperEventKind, PaperEventSource};
use crate::clock::new_york;
use crate::{
    Error, Result, SchwabClient,
    types::{
        common::AssetMainType,
        market_data::{Market, MarketHours, QuoteItem, equity_hours},
    },
};
use jiff::Timestamp;
use rust_decimal::Decimal;
use std::{collections::BTreeSet, sync::Arc, time::Duration};

/// Upper bound on one calendar or quote fetch; a slow broker must not stall
/// the clock indefinitely.
const FEED_DEADLINE: Duration = Duration::from_secs(10);

/// The US equity trading day `now` falls in: New York's calendar date. The
/// UTC date turns over at 8 pm Eastern (7 pm in winter), which would open
/// the next day's session hours early.
pub fn trading_date(now: Timestamp) -> jiff::civil::Date {
    now.to_zoned_datetime(new_york().clone()).date()
}

/// When the trading day `now` falls in began: midnight in New York.
pub fn trading_day_start(now: Timestamp) -> Timestamp {
    trading_date(now)
        .at(0, 0, 0, 0)
        .to_zoned_datetime(new_york().clone())
        .map_or(now, |midnight| midnight.timestamp())
}

fn deadline_exceeded() -> Error {
    Error::timeout(FEED_DEADLINE.as_secs())
}

pub fn regular_session_open(hours: &MarketHours, date: &str, at_ms: i64) -> Result<bool> {
    let deny = || Error::InvalidParameter("Missing or invalid broker calendar".into());
    if hours.date.as_deref() != Some(date) {
        return Err(deny());
    }
    if hours.is_open == Some(false) {
        return Ok(false);
    }
    if hours.is_open != Some(true) {
        return Err(deny());
    }
    let sessions = hours
        .session_hours
        .as_ref()
        .and_then(|h| h.regular_market.as_ref())
        .ok_or_else(deny)?;
    if sessions.is_empty() || sessions.len() > 8 {
        return Err(deny());
    }
    let mut open = false;
    let mut last_end = None;
    for session in sessions {
        let start = session
            .start
            .as_deref()
            .ok_or_else(deny)?
            .parse::<Timestamp>()
            .map_err(|_| deny())?
            .as_millisecond();
        let end = session
            .end
            .as_deref()
            .ok_or_else(deny)?
            .parse::<Timestamp>()
            .map_err(|_| deny())?
            .as_millisecond();
        if start >= end || last_end.is_some_and(|last| start < last) {
            return Err(deny());
        }
        last_end = Some(end);
        open |= start <= at_ms && at_ms < end;
    }
    Ok(open)
}
/// The multiplier must match the chosen feed's documented size units.
/// Uses `max(bid_time, ask_time)` as `source_at_ms` so one-sided BBO updates
/// advance instead of stalling behind the older side.
pub fn normalize_quote(
    symbol: &str,
    item: &QuoteItem,
    size_multiplier: Decimal,
) -> Result<PaperEventKind> {
    let (event, _, _) = normalize_quote_sides(symbol, item, size_multiplier, None)?;
    Ok(event)
}

/// Normalize a Schwab equity quote while tracking independent bid and ask
/// source timestamps. When `prev` is provided, an unchanged side's executable
/// size is zeroed so stale liquidity is never replenished, and a backward
/// timestamp on either side is rejected.
pub(crate) fn normalize_quote_sides(
    symbol: &str,
    item: &QuoteItem,
    size_multiplier: Decimal,
    prev: Option<(i64, i64)>,
) -> Result<(PaperEventKind, i64, i64)> {
    let deny = || {
        Error::InvalidParameter(
            "Paper feed requires identified real-time equity BBO, side timestamps and sizes".into(),
        )
    };
    if item.realtime != Some(true)
        || item.asset_main_type != Some(AssetMainType::Equity)
        || item.symbol.as_deref() != Some(symbol)
        || size_multiplier <= Decimal::ZERO
        || size_multiplier > Decimal::from(1000)
        || !size_multiplier.fract().is_zero()
    {
        return Err(deny());
    }
    let quote = item.quote.as_ref().ok_or_else(deny)?;
    let decimal = |v: Option<f64>| -> Result<Decimal> {
        let value = v.filter(|v| v.is_finite() && *v > 0.0).ok_or_else(deny)?;
        value.to_string().parse().map_err(|_| deny())
    };
    let size = |v: Option<i32>| -> Result<Decimal> {
        Decimal::from(v.filter(|v| *v >= 0).ok_or_else(deny)?)
            .checked_mul(size_multiplier)
            .ok_or_else(deny)
    };
    let bid_time = quote.bid_time.ok_or_else(deny)?;
    let ask_time = quote.ask_time.ok_or_else(deny)?;
    let mut bid_size = size(quote.bid_size)?;
    let mut ask_size = size(quote.ask_size)?;
    if let Some((prev_bid, prev_ask)) = prev {
        if bid_time < prev_bid || ask_time < prev_ask {
            return Err(deny());
        }
        if bid_time <= prev_bid {
            bid_size = Decimal::ZERO;
        }
        if ask_time <= prev_ask {
            ask_size = Decimal::ZERO;
        }
    }
    Ok((
        PaperEventKind::Quote {
            symbol: symbol.into(),
            source_at_ms: bid_time.max(ask_time),
            bid: decimal(quote.bid_price)?,
            ask: decimal(quote.ask_price)?,
            bid_size,
            ask_size,
        },
        bid_time,
        ask_time,
    ))
}

/// Owns a separate market-data client. Only read endpoints are called.
/// Use one feed driver per paper run; readiness fails closed when polling stops.
pub struct SchwabPaperFeed {
    market_data: Arc<SchwabClient>,
    paper: PaperBroker,
    symbols: Vec<String>,
    size_multiplier: Decimal,
    poll_lock: tokio::sync::Mutex<()>,
}
impl std::fmt::Debug for SchwabPaperFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchwabPaperFeed")
            .field("symbols", &self.symbols)
            .field("size_multiplier", &self.size_multiplier)
            .finish_non_exhaustive()
    }
}
/// The error that stops the feed. When the venue's state file was busy the
/// message says so, for whoever restarts the feed: nothing is wrong with the
/// state, and the feed started again will carry on.
fn stopped(error: Error) -> Error {
    match error {
        Error::StateBusy(message) => Error::StateBusy(format!(
            "the paper feed stopped because the state file was busy: {message}"
        )),
        other => other,
    }
}
impl SchwabPaperFeed {
    pub fn new(
        market_data: Arc<SchwabClient>,
        paper: PaperBroker,
        symbols: Vec<String>,
        size_multiplier: Decimal,
    ) -> Result<Self> {
        if paper.config().clock != PaperClockMode::Wall
            || symbols.is_empty()
            || symbols.len() > 100
            || symbols.iter().collect::<BTreeSet<_>>().len() != symbols.len()
            || symbols.iter().any(|s| s.is_empty() || s.len() > 32)
            || size_multiplier <= Decimal::ZERO
            || size_multiplier > Decimal::from(1000)
            || !size_multiplier.fract().is_zero()
        {
            return Err(Error::Config("Invalid paper feed configuration".into()));
        }
        Ok(Self {
            market_data,
            paper,
            symbols,
            size_multiplier,
            poll_lock: tokio::sync::Mutex::new(()),
        })
    }
    /// Bound each network read. Failure durably invalidates quotes; no simulated fill
    /// is synthesized to cover a missed or invalid upstream observation.
    pub async fn tick(&self) -> Result<()> {
        let _guard = self.poll_lock.lock().await;
        match self.poll().await {
            Ok(()) => Ok(()),
            Err(error) => {
                if let Err(disconnect_err) = self.publish(PaperEventKind::Disconnect).await {
                    tracing::error!(
                        error = %disconnect_err,
                        "paper feed: failed to publish disconnect after feed error"
                    );
                }
                Err(stopped(error))
            }
        }
    }
    async fn publish(&self, kind: PaperEventKind) -> Result<super::PaperEventResult> {
        self.paper
            .append_live_from(kind, PaperEventSource::SchwabRest)
            .await
    }
    async fn poll(&self) -> Result<()> {
        let today = trading_date(Timestamp::now());
        let date = today.to_string();
        // Do not cancel database mutations: blocking SQLite work may outlive a
        // dropped future and otherwise commit after the disconnect event.
        let hours = tokio::time::timeout(
            FEED_DEADLINE,
            self.market_data.get_market(Market::Equity, Some(today)),
        )
        .await
        .map_err(|_| deadline_exceeded())??;
        // Schwab keys a trading day by product code and a closed day by market
        // name, so the shared lookup decides; reading only `EQ` would turn every
        // holiday and weekend into a feed error and a disconnect.
        let hours = equity_hours(&hours)
            .ok_or_else(|| Error::InvalidParameter("Equity calendar absent".into()))?;
        let open = regular_session_open(hours, &date, Timestamp::now().as_millisecond())?;
        if self.paper.market_session().await? != (date.clone(), open) {
            self.publish(PaperEventKind::Session {
                session_id: date.clone(),
                open,
            })
            .await?;
        } else {
            self.publish(PaperEventKind::Clock).await?;
        }
        if !open {
            return Ok(());
        }
        let symbols: Vec<_> = self.symbols.iter().map(String::as_str).collect();
        let quotes = tokio::time::timeout(FEED_DEADLINE, self.market_data.get_quotes(&symbols))
            .await
            .map_err(|_| deadline_exceeded())??;
        if !regular_session_open(hours, &date, Timestamp::now().as_millisecond())? {
            self.publish(PaperEventKind::Session {
                session_id: date,
                open: false,
            })
            .await?;
            return Ok(());
        }
        // One symbol's bad quote (absent, crossed, stale, under a dollar)
        // costs that symbol its update, not every symbol its quotes: the
        // venue keeps judging the rest, and the skipped one ages out.
        for symbol in &self.symbols {
            let Some(item) = quotes.quotes.get(symbol) else {
                tracing::warn!(%symbol, "paper feed: Schwab returned no quote; skipped");
                continue;
            };
            let prev = self.paper.quote_side_watermarks(symbol).await?;
            let (event, bid_time, ask_time) =
                match normalize_quote_sides(symbol, item, self.size_multiplier, prev) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        tracing::warn!(%symbol, %error, "paper feed: unusable quote; skipped");
                        continue;
                    }
                };
            if prev.is_some_and(|(pb, pa)| bid_time <= pb && ask_time <= pa) {
                continue;
            }
            match self
                .paper
                .append_live_quote_with_sides(
                    event,
                    bid_time,
                    ask_time,
                    PaperEventSource::SchwabRest,
                )
                .await
            {
                Ok(_) => {}
                Err(error @ Error::InvalidParameter(_)) => {
                    tracing::warn!(%symbol, %error, "paper feed: the venue refused a quote; skipped");
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::trading_date;
    use jiff::civil::date;
    use jiff::tz::TimeZone;

    #[test]
    fn the_trading_day_is_new_yorks_date() {
        let utc = |y, m, d, h, mi, s| {
            date(y, m, d)
                .at(h, mi, s, 0)
                .to_zoned_datetime(TimeZone::UTC)
                .unwrap()
                .timestamp()
        };
        // 21:30 EDT on the 16th is already the 17th in UTC.
        let evening = utc(2024, 5, 17, 1, 30, 0);
        assert_eq!(trading_date(evening), date(2024, 5, 16));
        // 19:30 EST on the 16th, winter offset.
        let winter = utc(2024, 1, 17, 0, 30, 0);
        assert_eq!(trading_date(winter), date(2024, 1, 16));
        let open = utc(2024, 5, 17, 13, 30, 0);
        assert_eq!(trading_date(open), date(2024, 5, 17));
    }

    #[test]
    fn normalize_quote_sides_advances_one_sided_bbo_and_zeros_unchanged_side() {
        use super::*;
        let item: QuoteItem = serde_json::from_value(serde_json::json!({
            "symbol": "ABC",
            "assetMainType": "EQUITY",
            "realtime": true,
            "quote": {
                "bidPrice": 10.0, "askPrice": 10.5,
                "bidSize": 2, "askSize": 5,
                "bidTime": 100, "askTime": 120
            }
        }))
        .unwrap();
        let (event, bid_t, ask_t) =
            normalize_quote_sides("ABC", &item, Decimal::from(100), Some((100, 110))).unwrap();
        assert_eq!((bid_t, ask_t), (100, 120));
        match event {
            PaperEventKind::Quote {
                source_at_ms,
                bid_size,
                ask_size,
                ..
            } => {
                assert_eq!(source_at_ms, 120);
                assert_eq!(bid_size, Decimal::ZERO, "unchanged bid side must zero size");
                assert_eq!(ask_size, Decimal::from(500));
            }
            _ => panic!("expected quote"),
        }
        // Backward timestamp on either side is refused.
        assert!(normalize_quote_sides("ABC", &item, Decimal::from(100), Some((101, 110))).is_err());
    }
}
