//! A durable local cache of price history and recorded stream data.
//!
//! A backtest over weeks of minute bars is many price-history requests, and
//! the same window is usually read again on the next run. A [`HistoryStore`]
//! fetches each span once: it records which spans of which series it holds,
//! asks Schwab only for the gaps, in bounded chunks, and serves every later
//! read from its SQLite file.
//!
//! A span is marked complete only up to the start of the current New York
//! date, because the day's bars are still arriving. Bars from today are
//! stored but fetched again on the next read.
//!
//! The store also keeps what Schwab has no history API for: level-one quotes,
//! book snapshots and any other stream payload a recorder chooses to write,
//! keyed by kind, symbol and time, so a backtest can replay them.
//!
//! ```no_run
//! # async fn example(client: rustyschwab::SchwabClient) -> rustyschwab::Result<()> {
//! use rustyschwab::history::{BarSize, HistoryRequest, HistoryStore};
//!
//! let store = HistoryStore::open("candles.sqlite3".into()).await?;
//! let request = HistoryRequest::new("AAPL", BarSize::MINUTE, 1_767_225_600_000, 1_768_435_200_000);
//! let history = store.load(&client, &request).await?;
//! println!("{} candles", history.candles.len());
//! # Ok(()) }
//! ```
use crate::client::SchwabClient;
use crate::clock::new_york;
use crate::error::{Error, Result};
use crate::storage::sql;
use jiff::{Timestamp, ToSpan};
use rusqlite::{Connection, OptionalExtension, params};
use rustyschwab_types::market_data::{
    Candle, FrequencyType, PeriodType, PriceHistoryParams, PriceHistoryResponse,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const DAY_MS: i64 = 86_400_000;
/// Schema version kept in `PRAGMA user_version`.
const SCHEMA: i64 = 1;
/// How many times [`HistoryStore::load`] starts over when an
/// [`invalidate`](HistoryStore::invalidate) lands while it fetches.
const MAX_LOAD_ATTEMPTS: u32 = 3;
/// Maximum rows returned by a single [`HistoryStore::recorded`] query.
const MAX_RECORDED_ROWS: usize = 100_000;

/// The width of one candle in a series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BarSize {
    pub frequency_type: FrequencyType,
    pub frequency: i32,
}

impl BarSize {
    /// One-minute bars, the finest Schwab serves.
    pub const MINUTE: Self = Self {
        frequency_type: FrequencyType::Minute,
        frequency: 1,
    };
    pub const DAILY: Self = Self {
        frequency_type: FrequencyType::Daily,
        frequency: 1,
    };
    pub const WEEKLY: Self = Self {
        frequency_type: FrequencyType::Weekly,
        frequency: 1,
    };
    pub const MONTHLY: Self = Self {
        frequency_type: FrequencyType::Monthly,
        frequency: 1,
    };

    /// Bars of `frequency` units, checked against the frequencies Schwab
    /// accepts for `frequency_type` (1, 5, 10, 15 or 30 for minutes).
    pub fn new(frequency_type: FrequencyType, frequency: i32) -> Result<Self> {
        if !frequency_type.valid_frequencies().contains(&frequency) {
            return Err(Error::InvalidParameter(format!(
                "frequency {frequency} is not valid for frequencyType {}; expected one of {:?}",
                frequency_type.as_str(),
                frequency_type.valid_frequencies()
            )));
        }
        Ok(Self {
            frequency_type,
            frequency,
        })
    }

    /// The period type Schwab pairs with this frequency type.
    fn period_type(self) -> PeriodType {
        match self.frequency_type {
            FrequencyType::Minute => PeriodType::Day,
            _ => PeriodType::Year,
        }
    }

    /// The longest span one request asks for. Minute history is fetched ten
    /// days at a time; coarser bars a decade at a time.
    fn chunk_ms(self) -> i64 {
        match self.frequency_type {
            FrequencyType::Minute => 10 * DAY_MS,
            _ => 3_653 * DAY_MS,
        }
    }

    /// The width of one candle in milliseconds, when it is fixed. Weekly and
    /// monthly bars have none.
    pub fn duration_ms(self) -> Option<i64> {
        match self.frequency_type {
            FrequencyType::Minute => Some(i64::from(self.frequency) * 60_000),
            FrequencyType::Daily => Some(DAY_MS),
            _ => None,
        }
    }

    fn key(self) -> String {
        format!("{}:{}", self.frequency_type.as_str(), self.frequency)
    }
}

/// A span of one series: a symbol's bars of one size, with or without
/// extended-hours bars. Times are epoch milliseconds, both ends inclusive,
/// matching Schwab's `startDate` and `endDate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRequest {
    pub symbol: String,
    pub bars: BarSize,
    pub start_ms: i64,
    pub end_ms: i64,
    #[serde(default)]
    pub extended_hours: bool,
}

impl HistoryRequest {
    /// Regular-hours bars of `symbol` from `start_ms` through `end_ms`.
    pub fn new(symbol: impl Into<String>, bars: BarSize, start_ms: i64, end_ms: i64) -> Self {
        Self {
            symbol: symbol.into(),
            bars,
            start_ms,
            end_ms,
            extended_hours: false,
        }
    }

    pub fn with_extended_hours(mut self, extended_hours: bool) -> Self {
        self.extended_hours = extended_hours;
        self
    }

    fn validate(&self) -> Result<()> {
        if self.symbol.trim().is_empty() || self.symbol.len() > 64 || self.symbol.contains('|') {
            return Err(Error::InvalidParameter(
                "history symbol must be 1 to 64 characters and must not contain '|'".into(),
            ));
        }
        if self.start_ms < 0 || self.start_ms > self.end_ms {
            return Err(Error::InvalidParameter(
                "history start must be non-negative and not after the end".into(),
            ));
        }
        BarSize::new(self.bars.frequency_type, self.bars.frequency).map(|_| ())
    }

    fn series(&self) -> String {
        let session = if self.extended_hours { "eth" } else { "rth" };
        format!("{}|{}|{session}", self.symbol, self.bars.key())
    }

    fn params(&self, start_ms: i64, end_ms: i64) -> PriceHistoryParams {
        PriceHistoryParams {
            period_type: Some(self.bars.period_type()),
            frequency_type: Some(self.bars.frequency_type),
            frequency: Some(self.bars.frequency),
            start_date: Some(start_ms),
            end_date: Some(end_ms),
            need_extended_hours_data: Some(self.extended_hours),
            ..PriceHistoryParams::new(self.symbol.clone())
        }
    }
}

/// Where a [`HistoryStore`] fetches the spans it does not hold.
/// [`SchwabClient`] is the production source.
#[async_trait::async_trait]
pub trait HistorySource: Send + Sync {
    async fn price_history(&self, params: &PriceHistoryParams) -> Result<PriceHistoryResponse>;
}

#[async_trait::async_trait]
impl HistorySource for SchwabClient {
    async fn price_history(&self, params: &PriceHistoryParams) -> Result<PriceHistoryResponse> {
        self.get_price_history(params).await
    }
}

/// One recorded stream payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recorded {
    /// What was recorded, such as `LEVELONE_EQUITIES` or `NASDAQ_BOOK`.
    pub kind: String,
    pub symbol: String,
    pub at_ms: i64,
    pub payload: serde_json::Value,
}

/// The cache. Clones share one connection; reads and writes run on blocking
/// threads.
#[derive(Clone)]
pub struct HistoryStore {
    path: PathBuf,
    connection: Arc<parking_lot::Mutex<Connection>>,
}

impl std::fmt::Debug for HistoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl HistoryStore {
    /// Open or create the cache at `path`, creating its directory.
    pub async fn open(path: PathBuf) -> Result<Self> {
        let opened = path.clone();
        let connection = tokio::task::spawn_blocking(move || initialize(&opened))
            .await
            .map_err(|_| Error::Storage("History worker failed".into()))??;
        Ok(Self {
            path,
            connection: Arc::new(parking_lot::Mutex::new(connection)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let connection = self.connection.clone();
        tokio::task::spawn_blocking(move || f(&mut connection.lock()))
            .await
            .map_err(|_| Error::Storage("History worker failed".into()))?
    }

    /// The candles of `request`'s span that are in the cache, in time
    /// order. Nothing is fetched.
    pub async fn candles(&self, request: &HistoryRequest) -> Result<Vec<Candle>> {
        request.validate()?;
        let (series, start, end) = (request.series(), request.start_ms, request.end_ms);
        self.run(move |c| read_candles(c, &series, start, end))
            .await
    }

    /// The parts of `request`'s span the cache does not hold as complete,
    /// in time order.
    pub async fn missing(&self, request: &HistoryRequest) -> Result<Vec<(i64, i64)>> {
        request.validate()?;
        let (series, start, end) = (request.series(), request.start_ms, request.end_ms);
        self.run(move |c| Ok(gaps(&read_spans(c, &series)?, start, end)))
            .await
    }

    /// Store candles for `request`'s series, replacing any at the same
    /// times, and mark `complete` (inclusive) as held in full. Candles come
    /// from a fetch or from a recorder; only mark a span complete when every
    /// bar in it is present.
    pub async fn put_candles(
        &self,
        request: &HistoryRequest,
        candles: Vec<Candle>,
        complete: Option<(i64, i64)>,
    ) -> Result<()> {
        request.validate()?;
        if let Some((start, end)) = complete
            && (start < 0 || start > end)
        {
            return Err(Error::InvalidParameter(
                "complete span start must be non-negative and not after its end".into(),
            ));
        }
        let series = request.series();
        self.run(move |c| write_candles(c, &series, &candles, complete, None, None).map(drop))
            .await
    }

    /// `request`'s candles, fetching the spans the cache lacks from
    /// `source` first, at most one chunk per request. Fetched bars before
    /// the current New York date are marked complete; today's are stored
    /// and fetched again next time. (A weekly or monthly bar is final only
    /// once its week or month is over, so those are fetched again until then.)
    /// The span's end is clamped to now.
    pub async fn load(
        &self,
        source: &dyn HistorySource,
        request: &HistoryRequest,
    ) -> Result<PriceHistoryResponse> {
        self.load_at(source, request, Timestamp::now().as_millisecond())
            .await
    }

    async fn load_at(
        &self,
        source: &dyn HistorySource,
        request: &HistoryRequest,
        now_ms: i64,
    ) -> Result<PriceHistoryResponse> {
        request.validate()?;
        let mut bounded = request.clone();
        bounded.end_ms = bounded.end_ms.min(now_ms);
        let settled = settled_before(bounded.bars, now_ms)?;
        let mut attempts = 0;
        let candles = loop {
            let expected = if bounded.start_ms <= bounded.end_ms {
                match self.fill_gaps(source, &bounded, settled).await? {
                    Some(expected_gen) => Some(expected_gen),
                    None => {
                        attempts += 1;
                        if attempts >= MAX_LOAD_ATTEMPTS {
                            return Err(Error::StateBusy(format!(
                                "history for {} was invalidated during each of {MAX_LOAD_ATTEMPTS} \
                                 loads; try again",
                                request.symbol
                            )));
                        }
                        continue;
                    }
                }
            } else {
                None
            };
            let (series, symbol, start, end) = (
                request.series(),
                request.symbol.clone(),
                request.start_ms,
                request.end_ms,
            );
            let read = self
                .run(move |c| {
                    let tx = c.transaction().map_err(sql)?;
                    if let Some(expected) = expected
                        && generation(&tx, &symbol)? != expected
                    {
                        return Ok(None);
                    }
                    let candles = read_candles(&tx, &series, start, end)?;
                    Ok(Some(candles))
                })
                .await?;
            if let Some(candles) = read {
                break candles;
            }
            attempts += 1;
            if attempts >= MAX_LOAD_ATTEMPTS {
                return Err(Error::StateBusy(format!(
                    "history for {} was invalidated during each of {MAX_LOAD_ATTEMPTS} \
                     loads; try again",
                    request.symbol
                )));
            }
        };
        Ok(PriceHistoryResponse::new(request.symbol.clone(), candles))
    }

    /// Fetch and store the parts of `bounded` the cache lacks. Returns the
    /// verified invalidation generation, or `None` if
    /// [`invalidate`](Self::invalidate) ran for its symbol meanwhile: what
    /// was fetched before it may be what it meant to drop, so the rest is
    /// not stored and the caller starts over.
    async fn fill_gaps(
        &self,
        source: &dyn HistorySource,
        bounded: &HistoryRequest,
        settled: i64,
    ) -> Result<Option<i64>> {
        let symbol = bounded.symbol.clone();
        let generation = self.run(move |c| generation(c, &symbol)).await?;
        for (gap_start, gap_end) in self.missing(bounded).await? {
            let mut start = gap_start;
            while start <= gap_end {
                let end = start
                    .saturating_add(bounded.bars.chunk_ms() - 1)
                    .min(gap_end);
                let fetched = source.price_history(&bounded.params(start, end)).await?;
                let complete = (start < settled).then(|| (start, end.min(settled - 1)));
                let replace_window = (end >= settled).then(|| (start.max(settled), end));
                let (series, symbol) = (bounded.series(), bounded.symbol.clone());
                let stored = self
                    .run(move |c| {
                        write_candles(
                            c,
                            &series,
                            &fetched.candles,
                            complete,
                            replace_window,
                            Some((&symbol, generation)),
                        )
                    })
                    .await?;
                if !stored {
                    return Ok(None);
                }
                if end >= gap_end || end == i64::MAX {
                    break;
                }
                start = end + 1;
            }
        }
        Ok(Some(generation))
    }

    /// Append one recorded stream payload.
    pub async fn record(&self, entry: Recorded) -> Result<()> {
        self.record_all(vec![entry]).await
    }

    /// Append recorded stream payloads in one transaction.
    pub async fn record_all(&self, entries: Vec<Recorded>) -> Result<()> {
        if let Some(bad) = entries
            .iter()
            .find(|e| e.kind.is_empty() || e.symbol.is_empty() || e.at_ms < 0)
        {
            return Err(Error::InvalidParameter(format!(
                "recorded entry needs a kind, a symbol and a non-negative time: {:?}/{:?}",
                bad.kind, bad.symbol
            )));
        }
        self.run(move |c| {
            let tx = write_transaction(c)?;
            {
                let mut insert = tx
                    .prepare_cached(
                        "INSERT INTO recorded(kind, symbol, at_ms, payload) VALUES (?1, ?2, ?3, ?4)",
                    )
                    .map_err(sql)?;
                for entry in &entries {
                    insert
                        .execute(params![
                            entry.kind,
                            entry.symbol,
                            entry.at_ms,
                            entry.payload.to_string()
                        ])
                        .map_err(sql)?;
                }
            }
            tx.commit().map_err(sql)
        })
        .await
    }

    /// Recorded payloads of `kind` for `symbols` from `start_ms` through
    /// `end_ms`, in time order and, at one instant, in recording order.
    pub async fn recorded(
        &self,
        kind: &str,
        symbols: &[String],
        start_ms: i64,
        end_ms: i64,
    ) -> Result<Vec<Recorded>> {
        if start_ms > end_ms {
            return Err(Error::InvalidParameter(
                "recorded start_ms must not be after end_ms".into(),
            ));
        }
        let kind = kind.to_owned();
        let mut symbols = symbols.to_vec();
        symbols.sort_unstable();
        symbols.dedup();
        self.run(move |c| {
            let tx = c.transaction().map_err(sql)?;
            let mut statement = tx
                .prepare_cached(
                    "SELECT id, symbol, at_ms, payload FROM recorded \
                     WHERE kind = ?1 AND symbol = ?2 AND at_ms BETWEEN ?3 AND ?4 \
                     ORDER BY at_ms, id LIMIT ?5",
                )
                .map_err(sql)?;
            let mut collected: Vec<(i64, Recorded)> = Vec::new();
            for symbol in &symbols {
                let remaining = MAX_RECORDED_ROWS.saturating_sub(collected.len()) + 1;
                let rows = statement
                    .query_map(
                        params![kind, symbol, start_ms, end_ms, remaining as i64],
                        |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, String>(3)?,
                            ))
                        },
                    )
                    .map_err(sql)?;
                for row in rows {
                    let (id, symbol, at_ms, payload) = row.map_err(sql)?;
                    if collected.len() >= MAX_RECORDED_ROWS {
                        return Err(Error::InvalidParameter(format!(
                            "recorded query exceeds maximum of {MAX_RECORDED_ROWS} rows"
                        )));
                    }
                    collected.push((
                        id,
                        Recorded {
                            kind: kind.clone(),
                            symbol,
                            at_ms,
                            payload: serde_json::from_str(&payload)?,
                        },
                    ));
                }
            }
            drop(statement);
            // Sort globally by timestamp, breaking ties by global insertion order.
            collected.sort_by_key(|(id, r)| (r.at_ms, *id));
            Ok(collected.into_iter().map(|(_, r)| r).collect())
        })
        .await
    }

    /// Drop every cached candle and complete-span marker for `symbol` across all
    /// bar sizes and session modes (e.g. after a stock split invalidates unadjusted
    /// historical bars). Recorded stream payloads are untouched.
    ///
    /// `symbol` is matched as given, as the requests that cached it named
    /// it. A [`load`](Self::load) of the symbol that is fetching when this
    /// runs, in this process or another, stores none of what it fetched
    /// afterwards and starts over.
    pub async fn invalidate(&self, symbol: &str) -> Result<()> {
        let symbol = symbol.to_owned();
        if symbol.trim().is_empty() || symbol.len() > 64 || symbol.contains('|') {
            return Err(Error::InvalidParameter(
                "history symbol must be 1 to 64 characters".into(),
            ));
        }
        let lower = format!("{symbol}|");
        let upper = format!("{symbol}}}");
        self.run(move |c| {
            let tx = write_transaction(c)?;
            tx.execute(
                "DELETE FROM candles WHERE series >= ?1 AND series < ?2",
                params![lower, upper],
            )
            .map_err(sql)?;
            tx.execute(
                "DELETE FROM spans WHERE series >= ?1 AND series < ?2",
                params![lower, upper],
            )
            .map_err(sql)?;
            tx.execute(
                "INSERT INTO invalidations(symbol, generation) VALUES (?1, 1) \
                 ON CONFLICT(symbol) DO UPDATE SET generation = generation + 1",
                params![symbol],
            )
            .map_err(sql)?;
            tx.commit().map_err(sql)
        })
        .await
    }
}

/// A transaction that holds the write lock from its start. A deferred one
/// that reads before it writes (the spans, when a fetch returned no candles)
/// would have to upgrade its read to a write, and SQLite refuses that at
/// once, without calling the busy handler, while another connection writes
/// ([`lang_transaction`](https://www.sqlite.org/lang_transaction.html)).
fn write_transaction(c: &mut Connection) -> Result<rusqlite::Transaction<'_>> {
    c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(sql)
}

fn initialize(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let c = Connection::open(path).map_err(sql)?;
    c.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(sql)?;
    c.pragma_update(None, "journal_mode", "WAL").map_err(sql)?;
    let version: i64 = c
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(sql)?;
    if version > SCHEMA {
        return Err(Error::Storage(format!(
            "History store {} has schema {version}, newer than this SDK's {SCHEMA}",
            path.display()
        )));
    }
    if version < SCHEMA {
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS candles(series TEXT NOT NULL, at_ms INTEGER NOT NULL, \
                 open REAL NOT NULL, high REAL NOT NULL, low REAL NOT NULL, close REAL NOT NULL, \
                 volume INTEGER NOT NULL, PRIMARY KEY(series, at_ms)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS spans(series TEXT NOT NULL, start_ms INTEGER NOT NULL, \
                 end_ms INTEGER NOT NULL, PRIMARY KEY(series, start_ms));
             CREATE TABLE IF NOT EXISTS recorded(id INTEGER PRIMARY KEY AUTOINCREMENT, \
                 kind TEXT NOT NULL, symbol TEXT NOT NULL, at_ms INTEGER NOT NULL, payload TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS recorded_by_time ON recorded(kind, symbol, at_ms);
             CREATE TABLE IF NOT EXISTS invalidations(symbol TEXT PRIMARY KEY, \
                 generation INTEGER NOT NULL) WITHOUT ROWID;
             PRAGMA user_version = 1;",
        )
        .map_err(sql)?;
    }
    Ok(c)
}

/// Midnight in New York on the date `at_ms` falls on, in epoch milliseconds.
#[cfg(test)]
fn new_york_midnight(at_ms: i64) -> Result<i64> {
    let date = Timestamp::from_millisecond(at_ms)
        .map_err(|_| Error::InvalidParameter(format!("time {at_ms} is out of range")))?
        .to_zoned_datetime(new_york().clone())
        .date();
    midnight_of(date)
}

fn midnight_of(date: jiff::civil::Date) -> Result<i64> {
    date.at(0, 0, 0, 0)
        .to_zoned_datetime(new_york().clone())
        .map(|midnight| midnight.timestamp().as_millisecond())
        .map_err(|_| Error::InvalidParameter(format!("no New York midnight on {date}")))
}

/// The instant before which `bars` are final at `now_ms`: the start of the
/// New York day for minute and daily bars, but of the week (Monday) or the
/// month for weekly and monthly ones, since a weekly or monthly bar that
/// began before today is still accumulating.
fn settled_before(bars: BarSize, now_ms: i64) -> Result<i64> {
    let today = Timestamp::from_millisecond(now_ms)
        .map_err(|_| Error::InvalidParameter(format!("time {now_ms} is out of range")))?
        .to_zoned_datetime(new_york().clone())
        .date();
    let first_open_day = match bars.frequency_type {
        FrequencyType::Weekly => today
            .checked_sub(i64::from(today.weekday().to_monday_zero_offset()).days())
            .map_err(|_| Error::InvalidParameter(format!("date {today} is out of range")))?,
        FrequencyType::Monthly => today.first_of_month(),
        _ => today,
    };
    midnight_of(first_open_day)
}

fn read_candles(c: &Connection, series: &str, start: i64, end: i64) -> Result<Vec<Candle>> {
    let mut statement = c
        .prepare_cached(
            "SELECT at_ms, open, high, low, close, volume FROM candles \
             WHERE series = ?1 AND at_ms BETWEEN ?2 AND ?3 ORDER BY at_ms",
        )
        .map_err(sql)?;
    let rows = statement
        .query_map(params![series, start, end], |r| {
            Ok(Candle::new(
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .map_err(sql)?;
    rows.collect::<rusqlite::Result<_>>().map_err(sql)
}

fn read_spans(c: &Connection, series: &str) -> Result<Vec<(i64, i64)>> {
    let mut statement = c
        .prepare_cached("SELECT start_ms, end_ms FROM spans WHERE series = ?1 ORDER BY start_ms")
        .map_err(sql)?;
    let rows = statement
        .query_map(params![series], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(sql)?;
    rows.collect::<rusqlite::Result<_>>().map_err(sql)
}

/// How many times [`invalidate`](HistoryStore::invalidate) has run for
/// `symbol`.
fn generation(c: &Connection, symbol: &str) -> Result<i64> {
    c.query_row(
        "SELECT generation FROM invalidations WHERE symbol = ?1",
        params![symbol],
        |r| r.get(0),
    )
    .optional()
    .map(Option::unwrap_or_default)
    .map_err(sql)
}

/// Store `candles` and the `complete` span. When `replace_window` is set
/// (refetching an unsettled span), delete any stale candles inside that
/// inclusive range before inserting. With `unless_invalidated`, only write if
/// the symbol's [`generation`] is still the one given; false if not.
fn write_candles(
    c: &mut Connection,
    series: &str,
    candles: &[Candle],
    complete: Option<(i64, i64)>,
    replace_window: Option<(i64, i64)>,
    unless_invalidated: Option<(&str, i64)>,
) -> Result<bool> {
    let tx = write_transaction(c)?;
    if let Some((symbol, expected)) = unless_invalidated
        && generation(&tx, symbol)? != expected
    {
        return Ok(false);
    }
    if let Some((win_start, win_end)) = replace_window {
        tx.execute(
            "DELETE FROM candles WHERE series = ?1 AND at_ms BETWEEN ?2 AND ?3",
            params![series, win_start, win_end],
        )
        .map_err(sql)?;
    }
    {
        let mut insert = tx
            .prepare_cached(
                "INSERT OR REPLACE INTO candles(series, at_ms, open, high, low, close, volume) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .map_err(sql)?;
        for candle in candles {
            let prices = [candle.open, candle.high, candle.low, candle.close];
            if prices.iter().any(|p| !p.is_finite()) || candle.volume < 0 {
                return Err(Error::InvalidParameter(format!(
                    "candle at {} has a non-finite price or negative volume",
                    candle.datetime
                )));
            }
            insert
                .execute(params![
                    series,
                    candle.datetime,
                    candle.open,
                    candle.high,
                    candle.low,
                    candle.close,
                    candle.volume
                ])
                .map_err(sql)?;
        }
    }
    if let Some((span_start, span_end)) = complete {
        let q_start = span_start.saturating_sub(1);
        let q_end = span_end.saturating_add(1);
        let (merged_start, merged_end) = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT start_ms, end_ms FROM spans \
                     WHERE series = ?1 AND end_ms >= ?2 AND start_ms <= ?3",
                )
                .map_err(sql)?;
            let rows = stmt
                .query_map(params![series, q_start, q_end], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(sql)?;
            let mut min_start = span_start;
            let mut max_end = span_end;
            for row in rows {
                let (s, e) = row.map_err(sql)?;
                min_start = min_start.min(s);
                max_end = max_end.max(e);
            }
            (min_start, max_end)
        };
        tx.execute(
            "DELETE FROM spans WHERE series = ?1 AND end_ms >= ?2 AND start_ms <= ?3",
            params![series, q_start, q_end],
        )
        .map_err(sql)?;
        tx.execute(
            "INSERT INTO spans(series, start_ms, end_ms) VALUES (?1, ?2, ?3)",
            params![series, merged_start, merged_end],
        )
        .map_err(sql)?;
    }
    tx.commit().map_err(sql)?;
    Ok(true)
}

/// Sorted, non-overlapping, non-adjacent spans covering the same times.
#[cfg(test)]
fn merge(mut spans: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// The parts of `start..=end` that sorted, merged `spans` leave uncovered.
fn gaps(spans: &[(i64, i64)], start: i64, end: i64) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let mut cursor = start;
    for &(span_start, span_end) in spans {
        if span_end < cursor {
            continue;
        }
        if span_start > end {
            break;
        }
        if span_start > cursor {
            out.push((cursor, span_start - 1));
        }
        if span_end >= end {
            return out;
        }
        cursor = span_end.saturating_add(1);
    }
    out.push((cursor, end));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    const MINUTE: i64 = 60_000;
    /// 2026-01-05 09:30 New York, a Monday.
    const OPEN: i64 = 1_767_623_400_000;

    fn candle(at: i64, close: f64) -> Candle {
        Candle::new(at, close, close + 0.5, close - 0.5, close, 1_000)
    }

    /// Serves a minute bar for every minute of each requested span and
    /// records the spans asked for.
    #[derive(Default)]
    struct Fake {
        asked: Mutex<Vec<(i64, i64)>>,
    }

    #[async_trait::async_trait]
    impl HistorySource for Fake {
        async fn price_history(&self, params: &PriceHistoryParams) -> Result<PriceHistoryResponse> {
            params.validate()?;
            let (start, end) = (params.start_date.unwrap(), params.end_date.unwrap());
            self.asked.lock().push((start, end));
            let first = start.div_euclid(MINUTE) * MINUTE;
            let candles = (0..)
                .map(|i| first + i * MINUTE)
                .skip_while(|at| *at < start)
                .take_while(|at| *at <= end)
                .map(|at| candle(at, 100.0))
                .collect();
            Ok(PriceHistoryResponse::new(params.symbol.clone(), candles))
        }
    }

    async fn store() -> (tempfile::TempDir, HistoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path().join("cache/history.sqlite3"))
            .await
            .unwrap();
        (dir, store)
    }

    #[test]
    fn spans_merge_and_leave_gaps() {
        assert_eq!(
            merge(vec![(10, 20), (0, 5), (6, 8), (19, 30)]),
            vec![(0, 8), (10, 30)]
        );
        let spans = [(0, 8), (10, 30)];
        assert_eq!(gaps(&spans, 0, 30), vec![(9, 9)]);
        assert_eq!(gaps(&spans, 5, 40), vec![(9, 9), (31, 40)]);
        assert_eq!(gaps(&spans, 12, 20), vec![]);
        assert_eq!(gaps(&[], 3, 4), vec![(3, 4)]);
    }

    #[test]
    fn bar_sizes_follow_schwabs_tables() {
        assert!(BarSize::new(FrequencyType::Minute, 5).is_ok());
        assert!(BarSize::new(FrequencyType::Minute, 2).is_err());
        assert!(BarSize::new(FrequencyType::Daily, 5).is_err());
        assert_eq!(BarSize::MINUTE.duration_ms(), Some(MINUTE));
        assert_eq!(BarSize::WEEKLY.duration_ms(), None);
    }

    /// Marking a span complete when its fetch returned no candles reads the
    /// spans before it writes. With another process writing, that used to
    /// fail at once with `database is locked`; it now waits its turn.
    #[tokio::test]
    async fn an_empty_complete_span_waits_for_another_writer() {
        let (_dir, store) = store().await;
        let request = HistoryRequest::new("ABC", BarSize::MINUTE, OPEN, OPEN + 59 * MINUTE);
        let other = Connection::open(store.path()).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            other.execute_batch("COMMIT").unwrap();
        });
        store
            .put_candles(&request, Vec::new(), Some((OPEN, OPEN + 59 * MINUTE)))
            .await
            .unwrap();
        writer.join().unwrap();
        assert!(store.missing(&request).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_settled_span_is_fetched_once() {
        let (_dir, store) = store().await;
        let fake = Fake::default();
        let request = HistoryRequest::new("ABC", BarSize::MINUTE, OPEN, OPEN + 59 * MINUTE);
        let now = OPEN + 3 * DAY_MS;
        let first = store.load_at(&fake, &request, now).await.unwrap();
        assert_eq!(first.candles.len(), 60);
        assert_eq!(fake.asked.lock().len(), 1);
        let again = store.load_at(&fake, &request, now).await.unwrap();
        assert_eq!(again.candles, first.candles);
        assert_eq!(
            fake.asked.lock().len(),
            1,
            "a held span is not fetched again"
        );
        assert!(store.missing(&request).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_the_gap_is_fetched_and_long_spans_are_chunked() {
        let (_dir, store) = store().await;
        let fake = Fake::default();
        let now = OPEN + 40 * DAY_MS;
        let early = HistoryRequest::new("ABC", BarSize::MINUTE, OPEN, OPEN + 9 * MINUTE);
        store.load_at(&fake, &early, now).await.unwrap();
        let wide = HistoryRequest::new("ABC", BarSize::MINUTE, OPEN, OPEN + 25 * DAY_MS);
        store.load_at(&fake, &wide, now).await.unwrap();
        let asked = fake.asked.lock().clone();
        assert_eq!(
            asked[1].0,
            OPEN + 9 * MINUTE + 1,
            "starts just after the held span"
        );
        assert_eq!(asked.len(), 4, "25 days in chunks of at most 10");
        assert!(asked[1..].iter().all(|(s, e)| e - s < 10 * DAY_MS));
        assert_eq!(asked.last().unwrap().1, OPEN + 25 * DAY_MS);
    }

    #[tokio::test]
    async fn todays_bars_are_stored_but_fetched_again() {
        let (_dir, store) = store().await;
        let fake = Fake::default();
        let now = OPEN + 30 * MINUTE;
        let request = HistoryRequest::new("ABC", BarSize::MINUTE, OPEN - DAY_MS, OPEN + DAY_MS);
        let first = store.load_at(&fake, &request, now).await.unwrap();
        assert_eq!(
            first.candles.last().unwrap().datetime,
            now.div_euclid(MINUTE) * MINUTE,
            "the end is clamped to now"
        );
        let missing = store.missing(&request).await.unwrap();
        assert_eq!(missing[0].0, new_york_midnight(now).unwrap());
        store.load_at(&fake, &request, now).await.unwrap();
        let asked = fake.asked.lock().clone();
        assert_eq!(asked.len(), 2);
        assert_eq!(asked[1].0, new_york_midnight(now).unwrap());
    }

    /// A weekly or monthly bar that began before today is still taking in
    /// days. Stored as final it would never be repaired: Schwab returns no bar
    /// stamped before the start of the next request.
    #[tokio::test]
    async fn a_weekly_or_monthly_bar_is_fetched_again_until_its_period_ends() {
        let (_dir, store) = store().await;
        let fake = Fake::default();
        // Wednesday 2026-01-07 09:30 New York.
        let wednesday = OPEN + 2 * DAY_MS;
        let weekly = HistoryRequest::new("ABC", BarSize::WEEKLY, OPEN - 21 * DAY_MS, wednesday);
        store.load_at(&fake, &weekly, wednesday).await.unwrap();
        assert_eq!(
            store.missing(&weekly).await.unwrap()[0].0,
            new_york_midnight(OPEN).unwrap(),
            "this week's bar starts Monday and is not final"
        );

        // Thursday 2026-01-15; the month began 2026-01-01.
        let mid_month = OPEN + 10 * DAY_MS;
        let monthly = HistoryRequest::new("ABC", BarSize::MONTHLY, OPEN - 90 * DAY_MS, mid_month);
        store.load_at(&fake, &monthly, mid_month).await.unwrap();
        assert_eq!(
            store.missing(&monthly).await.unwrap()[0].0,
            new_york_midnight(OPEN - 4 * DAY_MS).unwrap(),
            "this month's bar starts on the 1st and is not final"
        );

        // Daily and minute bars still settle at the start of today.
        let daily = HistoryRequest::new("ABC", BarSize::DAILY, OPEN - 21 * DAY_MS, wednesday);
        store.load_at(&fake, &daily, wednesday).await.unwrap();
        assert_eq!(
            store.missing(&daily).await.unwrap()[0].0,
            new_york_midnight(wednesday).unwrap()
        );
    }

    #[tokio::test]
    async fn series_are_kept_apart() {
        let (_dir, store) = store().await;
        let fake = Fake::default();
        let now = OPEN + 3 * DAY_MS;
        let regular = HistoryRequest::new("ABC", BarSize::MINUTE, OPEN, OPEN + 4 * MINUTE);
        store.load_at(&fake, &regular, now).await.unwrap();
        let extended = regular.clone().with_extended_hours(true);
        assert!(store.candles(&extended).await.unwrap().is_empty());
        let other = HistoryRequest::new("XYZ", BarSize::MINUTE, OPEN, OPEN + 4 * MINUTE);
        assert_eq!(
            store.missing(&other).await.unwrap(),
            vec![(other.start_ms, other.end_ms)]
        );
    }

    #[tokio::test]
    async fn bad_input_is_refused() {
        let (_dir, store) = store().await;
        let backwards = HistoryRequest::new("ABC", BarSize::MINUTE, 10, 5);
        assert!(store.candles(&backwards).await.is_err());
        let request = HistoryRequest::new("ABC", BarSize::MINUTE, 0, 10);
        let mut nan = candle(0, 1.0);
        nan.close = f64::NAN;
        assert!(store.put_candles(&request, vec![nan], None).await.is_err());
        let blank = Recorded {
            kind: String::new(),
            symbol: "ABC".into(),
            at_ms: 0,
            payload: serde_json::json!({}),
        };
        assert!(store.record(blank).await.is_err());
    }

    #[tokio::test]
    async fn recordings_replay_in_time_order() {
        let (dir, store) = store().await;
        let entry = |symbol: &str, at_ms: i64, bid: f64| Recorded {
            kind: "LEVELONE_EQUITIES".into(),
            symbol: symbol.into(),
            at_ms,
            payload: serde_json::json!({ "bid": bid }),
        };
        store
            .record_all(vec![
                entry("B", 20, 2.0),
                entry("A", 10, 1.0),
                entry("A", 20, 1.5),
            ])
            .await
            .unwrap();
        store.record(entry("A", 30, 1.7)).await.unwrap();
        let reopened = HistoryStore::open(dir.path().join("cache/history.sqlite3"))
            .await
            .unwrap();
        let replay = reopened
            .recorded("LEVELONE_EQUITIES", &["A".into(), "B".into()], 0, 25)
            .await
            .unwrap();
        let seen: Vec<_> = replay
            .iter()
            .map(|r| (r.symbol.as_str(), r.at_ms))
            .collect();
        assert_eq!(seen, vec![("A", 10), ("B", 20), ("A", 20)]);
        assert_eq!(replay[0].payload["bid"], 1.0);
        assert!(
            reopened
                .recorded("NASDAQ_BOOK", &["A".into()], 0, 100)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite3");
        let c = Connection::open(&path).unwrap();
        c.pragma_update(None, "user_version", 99).unwrap();
        drop(c);
        assert!(HistoryStore::open(path).await.is_err());
    }

    #[test]
    fn midnight_is_new_york_local() {
        // 2026-01-05 09:30 EST is 14:30 UTC; midnight EST is 05:00 UTC.
        assert_eq!(
            new_york_midnight(OPEN).unwrap(),
            OPEN - (9 * 60 + 30) * MINUTE
        );
    }

    #[tokio::test]
    async fn invalidate_drops_candles_and_spans_only_for_target_symbol() {
        let (_dir, store) = store().await;
        let aapl = HistoryRequest::new("AAPL", BarSize::MINUTE, OPEN, OPEN + 2 * MINUTE);
        let msft = HistoryRequest::new("MSFT", BarSize::MINUTE, OPEN, OPEN + 2 * MINUTE);
        store
            .put_candles(
                &aapl,
                vec![candle(OPEN, 100.0)],
                Some((OPEN, OPEN + MINUTE)),
            )
            .await
            .unwrap();
        store
            .put_candles(
                &msft,
                vec![candle(OPEN, 200.0)],
                Some((OPEN, OPEN + MINUTE)),
            )
            .await
            .unwrap();
        store.invalidate("AAPL").await.unwrap();
        assert!(store.candles(&aapl).await.unwrap().is_empty());
        assert_eq!(
            store.missing(&aapl).await.unwrap(),
            vec![(OPEN, OPEN + 2 * MINUTE)]
        );
        assert_eq!(store.candles(&msft).await.unwrap().len(), 1);
    }

    /// Invalidates the store's symbol during its first `invalidating`
    /// fetches, which serve the price before a split; later ones serve the
    /// price after it.
    struct SplitMidLoad {
        store: HistoryStore,
        invalidating: Mutex<u32>,
    }

    #[async_trait::async_trait]
    impl HistorySource for SplitMidLoad {
        async fn price_history(&self, params: &PriceHistoryParams) -> Result<PriceHistoryResponse> {
            let before = {
                let mut left = self.invalidating.lock();
                let before = *left > 0;
                *left = left.saturating_sub(1);
                before
            };
            if before {
                self.store.invalidate(&params.symbol).await?;
            }
            let price = if before { 200.0 } else { 100.0 };
            let (start, end) = (params.start_date.unwrap(), params.end_date.unwrap());
            let candles = (start..=end)
                .step_by(MINUTE as usize)
                .map(|at| candle(at, price))
                .collect();
            Ok(PriceHistoryResponse::new(params.symbol.clone(), candles))
        }
    }

    #[tokio::test]
    async fn a_load_that_an_invalidation_overtakes_starts_over() {
        let (_dir, store) = store().await;
        let source = SplitMidLoad {
            store: store.clone(),
            invalidating: Mutex::new(1),
        };
        let request = HistoryRequest::new("ABC", BarSize::MINUTE, OPEN, OPEN + 4 * MINUTE);
        let loaded = store
            .load_at(&source, &request, OPEN + 3 * DAY_MS)
            .await
            .unwrap();
        assert_eq!(loaded.candles.len(), 5);
        assert!(loaded.candles.iter().all(|c| c.close == 100.0));
        assert!(store.missing(&request).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_load_invalidated_every_time_gives_up() {
        let (_dir, store) = store().await;
        let source = SplitMidLoad {
            store: store.clone(),
            invalidating: Mutex::new(u32::MAX),
        };
        let request = HistoryRequest::new("ABC", BarSize::MINUTE, OPEN, OPEN + 4 * MINUTE);
        let error = store
            .load_at(&source, &request, OPEN + 3 * DAY_MS)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::StateBusy(_)), "{error:?}");
        assert!(store.candles(&request).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn history_wave2b_guards_pipe_gaps_merge_and_recorded_bounds() {
        assert_eq!(gaps(&[(0, i64::MAX)], 0, i64::MAX), vec![]);
        let (_dir, store) = store().await;
        let bad_sym = HistoryRequest::new("A|B", BarSize::MINUTE, 0, 10);
        assert!(store.candles(&bad_sym).await.is_err());

        // Overlapping/adjacent merge leaves disjoint span untouched.
        let req = HistoryRequest::new("AAPL", BarSize::MINUTE, 0, 100);
        store
            .put_candles(&req, vec![], Some((0, 10)))
            .await
            .unwrap();
        store
            .put_candles(&req, vec![], Some((20, 30)))
            .await
            .unwrap();
        store
            .put_candles(&req, vec![], Some((11, 15)))
            .await
            .unwrap();
        assert_eq!(
            store.missing(&req).await.unwrap(),
            vec![(16, 19), (31, 100)]
        );

        // recorded() validates start_ms <= end_ms and deduplicates symbols.
        assert!(store.recorded("K", &["AAPL".into()], 20, 10).await.is_err());
        store
            .record(Recorded {
                kind: "K".into(),
                symbol: "AAPL".into(),
                at_ms: 5,
                payload: serde_json::json!({"ok": true}),
            })
            .await
            .unwrap();
        let rows = store
            .recorded("K", &["AAPL".into(), "AAPL".into()], 0, 10)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn put_candles_rejects_negative_complete_start_and_fill_gaps_drops_stale_unsettled() {
        let (_dir, store) = store().await;
        let req = HistoryRequest::new("ABC", BarSize::MINUTE, OPEN, OPEN + 5 * MINUTE);
        assert!(
            store
                .put_candles(&req, vec![], Some((-1, 10)))
                .await
                .is_err()
        );

        // Seed a stale candle in today's unsettled window.
        let now = OPEN + 10 * MINUTE;
        store
            .put_candles(&req, vec![candle(OPEN + MINUTE, 999.0)], None)
            .await
            .unwrap();
        assert_eq!(store.candles(&req).await.unwrap().len(), 1);

        struct OnlyTwo;
        #[async_trait::async_trait]
        impl HistorySource for OnlyTwo {
            async fn price_history(
                &self,
                params: &PriceHistoryParams,
            ) -> Result<PriceHistoryResponse> {
                Ok(PriceHistoryResponse::new(
                    params.symbol.clone(),
                    vec![candle(OPEN + 2 * MINUTE, 100.0)],
                ))
            }
        }
        let loaded = store.load_at(&OnlyTwo, &req, now).await.unwrap();
        assert_eq!(loaded.candles.len(), 1);
        assert_eq!(loaded.candles[0].datetime, OPEN + 2 * MINUTE);
    }
}
