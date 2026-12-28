//! Shared fixtures for wiremock-backed integration tests.
#![allow(dead_code)]

use jiff::{SignedDuration, Timestamp};
use rustyschwab::auth::{FileTokenStore, TokenSet, TokenStore, TokenStoreKind};
use rustyschwab::clock::ManualClock;
use rustyschwab::execution::OrderJournal;
use rustyschwab::storage::StateDatabase;
use rustyschwab::{SchwabClient, SchwabConfig};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use wiremock::MockServer;

/// A client pointed at `server` with a pre-seeded file token store.
///
/// `expired` seeds an access token that is already past its expiry so the
/// first request must refresh; otherwise the token is good for 20 minutes.
pub fn mock_client(
    server: &MockServer,
    expired: bool,
) -> (SchwabClient, tempfile::TempDir, TokenSet) {
    mock_client_with(server, expired, |_| {})
}

/// [`mock_client`] with a final adjustment to the configuration.
pub fn mock_client_with(
    server: &MockServer,
    expired: bool,
    adjust: impl FnOnce(&mut SchwabConfig),
) -> (SchwabClient, tempfile::TempDir, TokenSet) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = SchwabConfig::default();
    config.oauth.app_key = "12345678901234567890123456789012".into();
    config.oauth.app_secret = "1234567890123456".into();
    config.oauth.token_store_kind = TokenStoreKind::File;
    config.oauth.tokens_file = dir.path().join("tokens.json");
    config.oauth.auto_refresh = false;
    config.oauth.capture_callback = false;
    config.oauth.token_url = format!("{}/oauth/token", server.uri());
    config.client.base_url = server.uri();
    config.client.rate_limit.enabled = false;
    config.client.retry.initial_backoff = Duration::from_millis(1);
    config.client.retry.max_backoff = Duration::from_millis(2);
    config.streaming = None;
    let issued = Timestamp::now() - SignedDuration::from_hours(2 * 24);
    let mut tokens = TokenSet::new(
        "old_access".into(),
        "same_refresh".into(),
        "".into(),
        "Bearer".into(),
        1800,
        "".into(),
        issued,
    );
    tokens.expires_at = if expired {
        Timestamp::now() - SignedDuration::from_secs(60)
    } else {
        Timestamp::now() + SignedDuration::from_secs(20 * 60)
    };
    FileTokenStore::new(config.oauth.tokens_file.clone())
        .save(&tokens)
        .unwrap();
    adjust(&mut config);
    (SchwabClient::new(config).unwrap(), dir, tokens)
}

/// The baseline age a risk policy trusts when it leaves
/// `max_snapshot_age_ms` out. The fixtures that use it keep their state on
/// a [`stopped_clock`], so a runner that stalls between reconciling and an
/// order does not age the baseline.
pub const DEFAULT_SNAPSHOT_AGE_MS: i64 = 5_000;

/// A clock stopped at the current time: nothing a store on it keeps ages
/// unless the test moves it.
pub fn stopped_clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(Timestamp::now()))
}

/// The journal at `path`, its store on a [`stopped_clock`].
pub fn stopped_journal(path: PathBuf) -> OrderJournal {
    OrderJournal::with_clock(path, stopped_clock())
}

/// What `database`'s clock reads, in milliseconds since the epoch.
pub fn now_ms(database: &StateDatabase) -> i64 {
    database.clock().now().as_millisecond()
}

/// Record in `database` that Schwab calls each of `symbols` plain common
/// stock, as the built-in risk provider's screen of a buy of it would have
/// now, by the store's clock, for tests that reserve or check through the
/// provider directly.
pub fn common_stock(database: &StateDatabase, symbols: &[&str]) {
    let connection = rusqlite::Connection::open(database.path()).unwrap();
    let screened_at = now_ms(database);
    for symbol in symbols {
        connection
            .execute(
                "INSERT OR REPLACE INTO instrument_types VALUES(?1,'EQUITY','COE',?2)",
                rusqlite::params![symbol, screened_at],
            )
            .unwrap();
    }
}
