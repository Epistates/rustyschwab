//! The time a client and its state store judge by.
//!
//! Every reading that is compared with a time the library keeps, or is kept
//! to be compared later, comes from the store's [`Clock`]: a baseline's age,
//! an approval's or a lease's expiry, the request quota's windows, an
//! instrument type's lifetime, the trading day of the cash transfers, a
//! submission's creation and a reconciliation pass's start. A client's
//! clock is [`ClientConfig::clock`], and the state store it opens takes the
//! same one. It is the system's clock unless a test sets a
//! [`ManualClock`], which moves only when told to.
//!
//! Three kinds of reading stay on the system's clock: those compared only
//! with times Schwab sets (token lifetimes, a `Retry-After` date, the
//! window of an order or price-history request), records kept for people
//! to read (the audit trail, the activity log, a migration's date, the
//! recovery worker's last success), and the paper venue's, whose clock mode
//! decides its time. Durations (a call's deadline, a wait for a lock, a
//! backoff, a heartbeat) are measured with an `Instant`, which no
//! wall-clock step can move; tests control the async ones with
//! `tokio::time::pause`.
//!
//! [`ClientConfig::clock`]: crate::config::ClientConfig::clock

use chrono::{DateTime, TimeDelta, Utc};
use std::sync::Arc;

/// A source of the current time.
pub trait Clock: std::fmt::Debug + Send + Sync {
    /// The current time.
    fn now(&self) -> DateTime<Utc>;
}

/// The system's clock: [`Utc::now`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// The default clock of a client and a state store.
pub(crate) fn system() -> Arc<dyn Clock> {
    Arc::new(SystemClock)
}

/// A clock that stands still until it is set or advanced, so that a test
/// decides exactly how old every reading is. Nothing ages on it by itself:
/// a lease, an approval or a request quota's window ends only when the
/// clock is moved past it.
#[derive(Debug)]
pub struct ManualClock {
    now: parking_lot::Mutex<DateTime<Utc>>,
}

impl ManualClock {
    /// A clock stopped at `at`.
    pub fn new(at: DateTime<Utc>) -> Self {
        Self {
            now: parking_lot::Mutex::new(at),
        }
    }

    /// Stop the clock at `at`, which may be earlier than it reads now, as
    /// a system clock is after it steps back.
    pub fn set(&self, at: DateTime<Utc>) {
        *self.now.lock() = at;
    }

    /// Move the clock by `by`, back if it is negative.
    ///
    /// # Panics
    ///
    /// If the time it would read is outside the range of [`DateTime`].
    pub fn advance(&self, by: TimeDelta) {
        let mut now = self.now.lock();
        *now = now
            .checked_add_signed(by)
            .expect("a manual clock moved outside the range of dates");
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manual_clock_reads_what_it_was_set_to_and_moves_only_when_told() {
        let start = DateTime::from_timestamp_millis(1_700_000_000_000).unwrap();
        let clock = ManualClock::new(start);
        assert_eq!(clock.now(), start);
        clock.advance(TimeDelta::milliseconds(1));
        assert_eq!(clock.now(), start + TimeDelta::milliseconds(1));
        clock.advance(TimeDelta::milliseconds(-2));
        assert_eq!(clock.now(), start - TimeDelta::milliseconds(1));
        clock.set(start);
        assert_eq!(clock.now(), start);
    }

    #[test]
    fn the_system_clock_reads_the_system_time() {
        let before = Utc::now();
        let read = SystemClock.now();
        assert!(before <= read && read <= Utc::now());
    }
}
