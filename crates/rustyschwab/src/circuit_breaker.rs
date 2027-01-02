//! Circuit breaker pattern for cascading failure prevention.
//!
//! This module implements a three-state circuit breaker following the standard pattern:
//!
//! ```text
//!                    ┌───────────┐
//!            success │           │ failure threshold
//!       ┌────────────┤  Closed   ├─────────────┐
//!       │            │           │             │
//!       │            └───────────┘             │
//!       │                                      ▼
//!  ┌────┴────┐                           ┌─────────┐
//!  │         │                           │         │
//!  │ Closed  │◄──success threshold───────┤  Open   │
//!  │         │                           │         │
//!  └────┬────┘                           └────┬────┘
//!       │                                     │
//!       │ failure       ┌───────────┐         │ timeout
//!       └──────────────►│ Half-Open │◄────────┘
//!                       └───────────┘
//! ```
//!
//! # States
//!
//! - **Closed**: Normal operation. Requests pass through. Failures are counted.
//! - **Open**: Circuit is tripped. Requests fail immediately without execution.
//! - **Half-Open**: Testing state. Limited requests allowed to probe recovery.
//!
//! # Example
//!
//! ```no_run
//! use rustyschwab::Error;
//! use rustyschwab::circuit_breaker::CircuitBreaker;
//! use rustyschwab::config::CircuitBreakerConfig;
//!
//! # async fn run() {
//! let config = CircuitBreakerConfig::default();
//! let breaker = CircuitBreaker::new(config);
//!
//! // Execute with circuit breaker protection
//! let result = breaker
//!     .call(|| async {
//!         // Your fallible operation here
//!         Ok::<_, Error>(42)
//!     })
//!     .await;
//! # let _ = result;
//! # }
//! ```

use crate::config::CircuitBreakerConfig;
use crate::error::{Error, Result};
use parking_lot::Mutex;
use std::future::Future;
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

struct State {
    kind: CircuitState,
    generation: u64,
    failures: u32,
    successes: u32,
    probes: u32,
    opened: Option<Instant>,
}

pub struct CircuitBreaker {
    config: CircuitBreakerConfig,
    state: Mutex<State>,
}

// Returning or cancelling the future releases its probe. Old completions
// cannot modify a newer recovery generation.
struct Permit<'a> {
    breaker: &'a CircuitBreaker,
    generation: u64,
    probe: bool,
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut s = self.breaker.state.lock();
        if self.probe && s.generation == self.generation {
            s.probes = s.probes.saturating_sub(1);
        }
    }
}

impl std::fmt::Debug for CircuitBreaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CircuitBreaker")
            .field("state", &self.state())
            .field("config", &self.config)
            .finish()
    }
}

impl CircuitBreaker {
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            config,
            state: Mutex::new(State {
                kind: CircuitState::Closed,
                generation: 0,
                failures: 0,
                successes: 0,
                probes: 0,
                opened: None,
            }),
        }
    }
    pub fn state(&self) -> CircuitState {
        let s = self.state.lock();
        if self.config.enabled
            && s.kind == CircuitState::Open
            && s.opened
                .is_some_and(|t| t.elapsed() >= self.config.open_duration)
        {
            CircuitState::HalfOpen
        } else {
            s.kind
        }
    }
    pub fn failure_count(&self) -> u32 {
        self.state.lock().failures
    }
    fn transition(s: &mut State, next: CircuitState) -> Option<(CircuitState, CircuitState)> {
        let from = s.kind;
        s.kind = next;
        s.generation = s.generation.wrapping_add(1);
        s.probes = 0;
        s.successes = 0;
        s.opened = if next == CircuitState::Open {
            Some(Instant::now())
        } else {
            None
        };
        if next == CircuitState::Closed {
            s.failures = 0;
        }
        (from != next).then_some((from, next))
    }
    fn ready(&self, s: &mut State) -> (bool, Option<(CircuitState, CircuitState)>) {
        if !self.config.enabled {
            return (true, None);
        }
        let mut transitioned = None;
        if s.kind == CircuitState::Open
            && s.opened
                .is_some_and(|t| t.elapsed() >= self.config.open_duration)
        {
            transitioned = Self::transition(s, CircuitState::HalfOpen);
        }
        let allowed = s.kind == CircuitState::Closed
            || (s.kind == CircuitState::HalfOpen
                && s.probes < self.config.half_open_max_requests.max(1));
        (allowed, transitioned)
    }
    /// Advisory check; does not consume a probe. `call` atomically reserves it.
    pub fn is_allowed(&self) -> bool {
        let (allowed, transitioned) = {
            let mut s = self.state.lock();
            self.ready(&mut s)
        };
        if let Some((from, to)) = transitioned {
            record_transition(from, to);
        }
        allowed
    }
    pub async fn call<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.call_inner(None, f).await
    }
    /// Like [`call`](Self::call), storing the acquired generation into
    /// `gen_slot` right after `ready()` transitions and acquires the permit.
    #[allow(dead_code)] // Wired in Wave 2 by `client.rs`.
    pub(crate) async fn call_with_generation<F, Fut, T>(
        &self,
        gen_slot: &std::sync::atomic::AtomicU64,
        f: F,
    ) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.call_inner(Some(gen_slot), f).await
    }
    async fn call_inner<F, Fut, T>(
        &self,
        gen_slot: Option<&std::sync::atomic::AtomicU64>,
        f: F,
    ) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let (permit, transitioned) = {
            let mut s = self.state.lock();
            let (allowed, transitioned) = self.ready(&mut s);
            if !allowed {
                drop(s);
                if let Some((from, to)) = transitioned {
                    record_transition(from, to);
                }
                return Err(Error::CircuitOpen);
            }
            let probe = self.config.enabled && s.kind == CircuitState::HalfOpen;
            if probe {
                s.probes += 1;
            }
            let generation = s.generation;
            if let Some(slot) = gen_slot {
                slot.store(generation, std::sync::atomic::Ordering::Release);
            }
            (
                Permit {
                    breaker: self,
                    generation,
                    probe,
                },
                transitioned,
            )
        };
        if let Some((from, to)) = transitioned {
            record_transition(from, to);
        }
        let result = f().await;
        self.record(permit.generation, responded(&result), unhealthy(&result));
        result
    }
    /// Current state-machine generation, used to guard asynchronous
    /// failure accounting such as [`record_unanswered`](Self::record_unanswered).
    pub(crate) fn generation(&self) -> u64 {
        self.state.lock().generation
    }
    /// Count a request that was sent and never answered before the caller's
    /// deadline (the deadline drops the call before the breaker sees it).
    /// Calls that started in an earlier `generation` are ignored.
    pub(crate) fn record_unanswered(&self, generation: u64) {
        self.record(generation, false, true);
    }
    fn record(&self, generation: u64, success: bool, failure: bool) {
        if !self.config.enabled {
            return;
        }
        let transitioned = {
            let mut s = self.state.lock();
            if s.generation != generation {
                return;
            }
            match s.kind {
                CircuitState::Closed if failure => {
                    s.failures += 1;
                    if s.failures >= self.config.failure_threshold.max(1) {
                        Self::transition(&mut s, CircuitState::Open)
                    } else {
                        None
                    }
                }
                CircuitState::Closed if success => {
                    s.failures = 0;
                    None
                }
                CircuitState::HalfOpen if failure => Self::transition(&mut s, CircuitState::Open),
                CircuitState::HalfOpen if success => {
                    s.successes += 1;
                    if s.successes >= self.config.success_threshold.max(1) {
                        Self::transition(&mut s, CircuitState::Closed)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        if let Some((from, to)) = transitioned {
            record_transition(from, to);
        }
    }
    #[cfg(test)]
    fn record_failure(&self) {
        let g = self.state.lock().generation;
        self.record(g, false, true);
    }
    #[cfg(test)]
    fn record_success(&self) {
        let g = self.state.lock().generation;
        self.record(g, true, false);
    }
    pub fn reset(&self) {
        let transitioned = Self::transition(&mut self.state.lock(), CircuitState::Closed);
        if let Some((from, to)) = transitioned {
            record_transition(from, to);
        }
    }
}

/// The service answered: a success, or a permanent client error. A 429 is
/// an answer too: the broker is up and pacing this credential, which the
/// request budget and `Retry-After` handle, and tripping the one shared
/// breaker on it would refuse orders because of read traffic.
fn responded<T>(result: &Result<T>) -> bool {
    match result {
        Ok(_) => true,
        Err(Error::RateLimit { .. }) => true,
        Err(e) => e.http_status().is_some_and(|s| s.is_client_error()) && !e.is_retryable(),
    }
}

/// The service may be unhealthy: a transport failure, timeout or 5xx.
/// Local validation and auth failures are neither; the permit still releases.
fn unhealthy<T>(result: &Result<T>) -> bool {
    result
        .as_ref()
        .err()
        .is_some_and(|e| e.is_retryable() && !matches!(e, Error::RateLimit { .. }))
}

/// Emit the transition counter + state gauge. Split out so the
/// transition_to_* methods don't each duplicate the metric glue.
fn record_transition(from: CircuitState, to: CircuitState) {
    metrics::counter!(
        crate::metrics::CIRCUIT_TRANSITIONS_TOTAL,
        "from" => crate::metrics::circuit_state_name(from),
        "to" => crate::metrics::circuit_state_name(to),
    )
    .increment(1);
    metrics::gauge!(crate::metrics::CIRCUIT_STATE).set(crate::metrics::circuit_state_value(to));
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new(CircuitBreakerConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_circuit_breaker_starts_closed() {
        let breaker = CircuitBreaker::default();
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert!(breaker.is_allowed());
    }

    #[test]
    fn test_circuit_opens_after_threshold() {
        let config = CircuitBreakerConfig {
            failure_threshold: 3,
            ..Default::default()
        };
        let breaker = CircuitBreaker::new(config);

        // Record failures up to threshold
        for _ in 0..3 {
            breaker.record_failure();
        }

        assert_eq!(breaker.state(), CircuitState::Open);
        assert!(!breaker.is_allowed());
    }

    #[test]
    fn test_success_resets_failure_count() {
        let config = CircuitBreakerConfig {
            failure_threshold: 3,
            ..Default::default()
        };
        let breaker = CircuitBreaker::new(config);

        // Record some failures
        breaker.record_failure();
        breaker.record_failure();
        assert_eq!(breaker.failure_count(), 2);

        // Success should reset
        breaker.record_success();
        assert_eq!(breaker.failure_count(), 0);
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    /// Rate limiting proves the broker is answering: however many 429s,
    /// the breaker stays closed, so reads cannot lock out order submission.
    #[tokio::test]
    async fn rate_limits_never_open_the_breaker() {
        let breaker = CircuitBreaker::new(CircuitBreakerConfig {
            failure_threshold: 2,
            ..Default::default()
        });
        for _ in 0..10 {
            let _ = breaker
                .call(|| async { Err::<(), _>(Error::RateLimit { retry_after: 1 }) })
                .await;
        }
        assert_eq!(breaker.state(), CircuitState::Closed);
        for _ in 0..2 {
            let _ = breaker
                .call(|| async { Err::<(), _>(Error::ConnectionClosed) })
                .await;
        }
        assert_eq!(breaker.state(), CircuitState::Open);
    }

    #[test]
    fn test_disabled_breaker_always_allows() {
        let config = CircuitBreakerConfig {
            enabled: false,
            failure_threshold: 1,
            ..Default::default()
        };
        let breaker = CircuitBreaker::new(config);

        // Even with failures, should allow
        breaker.record_failure();
        breaker.record_failure();
        assert!(breaker.is_allowed());
    }

    #[test]
    fn test_manual_reset() {
        let config = CircuitBreakerConfig {
            failure_threshold: 2,
            ..Default::default()
        };
        let breaker = CircuitBreaker::new(config);

        // Open the circuit
        breaker.record_failure();
        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);

        // Manual reset
        breaker.reset();
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert_eq!(breaker.failure_count(), 0);
        assert!(breaker.is_allowed());
    }

    #[tokio::test]
    async fn test_call_records_success() {
        let breaker = CircuitBreaker::default();

        let result: Result<i32> = breaker.call(|| async { Ok(42) }).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 42);
        assert_eq!(breaker.failure_count(), 0);
    }

    #[tokio::test]
    async fn test_call_records_failure() {
        let config = CircuitBreakerConfig {
            failure_threshold: 5,
            ..Default::default()
        };
        let breaker = CircuitBreaker::new(config);

        let result: Result<i32> = breaker
            .call(|| async { Err(Error::ConnectionClosed) })
            .await;

        assert!(result.is_err());
        assert_eq!(breaker.failure_count(), 1);
    }

    #[tokio::test]
    async fn test_open_circuit_fails_fast() {
        let config = CircuitBreakerConfig {
            failure_threshold: 2,
            open_duration: Duration::from_secs(60), // Long timeout for test
            ..Default::default()
        };
        let breaker = CircuitBreaker::new(config);

        // Open the circuit
        breaker.record_failure();
        breaker.record_failure();

        // Should fail immediately without executing
        let result: Result<i32> = breaker.call(|| async { Ok(42) }).await;

        assert!(result.is_err());
        assert!(matches!(result, Err(Error::CircuitOpen)));
    }

    /// Regression: the previous `update_failure_time` implementation
    /// stored `Instant::now().elapsed()` (always ~0), which left the
    /// breaker stuck Open forever. Verify a short `open_duration`
    /// elapses into HalfOpen and allows a probe request through.
    #[tokio::test]
    async fn test_open_transitions_to_half_open_after_timeout() {
        let config = CircuitBreakerConfig {
            failure_threshold: 1,
            open_duration: Duration::from_millis(50),
            ..Default::default()
        };
        let breaker = CircuitBreaker::new(config);

        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);
        assert!(!breaker.is_allowed());

        tokio::time::sleep(Duration::from_millis(80)).await;

        // First is_allowed() call after timeout should transition to
        // HalfOpen and allow exactly `half_open_max_requests` probes.
        assert!(
            breaker.is_allowed(),
            "breaker should flip to HalfOpen once open_duration elapses"
        );
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
    }

    #[test]
    fn record_unanswered_ignores_stale_generation() {
        let config = CircuitBreakerConfig {
            failure_threshold: 1,
            open_duration: Duration::from_secs(60),
            ..Default::default()
        };
        let breaker = CircuitBreaker::new(config);
        let stale_gen = breaker.generation();
        breaker.reset(); // bumps generation
        breaker.record_unanswered(stale_gen);
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert_eq!(breaker.failure_count(), 0);
        let current_gen = breaker.generation();
        breaker.record_unanswered(current_gen);
        assert_eq!(breaker.state(), CircuitState::Open);
    }

    #[tokio::test]
    async fn state_reports_half_open_after_elapsed_and_call_with_generation_records_it() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let config = CircuitBreakerConfig {
            failure_threshold: 1,
            success_threshold: 1,
            open_duration: Duration::from_millis(30),
            ..Default::default()
        };
        let breaker = CircuitBreaker::new(config);
        breaker.record_failure();
        let open_gen = breaker.generation();
        assert_eq!(breaker.state(), CircuitState::Open);

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            breaker.state(),
            CircuitState::HalfOpen,
            "state() must reflect elapsed open_duration without waiting for is_allowed()"
        );

        let slot = AtomicU64::new(0);
        let res = breaker
            .call_with_generation(&slot, || async { Ok(7) })
            .await;
        assert_eq!(res.unwrap(), 7);
        assert_ne!(slot.load(Ordering::Acquire), open_gen);
        assert_eq!(breaker.state(), CircuitState::Closed);
    }
}
