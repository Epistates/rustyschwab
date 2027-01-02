//! Retry policy with exponential backoff and configurable behavior.
//!
//! This module provides a flexible, composable retry mechanism with manual control.
//! It supports:
//! - Exponential backoff with configurable multiplier and bounds
//! - Status code-based retry decisions (retryable vs permanent failures)
//! - Rate limit handling with explicit `Retry-After` headers
//! - Maximum retry attempts

use crate::config::RetryConfig;
use crate::error::{Error, Result};
use rand::RngExt;
use std::future::Future;
use std::time::Duration;
use tracing::debug;

/// Implements retry logic with exponential backoff and intelligent error handling.
///
/// The retry policy respects:
/// - `Retry-After` headers from the server (takes precedence)
/// - Exponential backoff for other transient errors
/// - Maximum retry count limits
/// - Status codes that are retryable (500, 502, 503, etc.)
///
/// # Example
/// ```no_run
/// use rustyschwab::Error;
/// use rustyschwab::config::RetryConfig;
/// use rustyschwab::retry::RetryPolicy;
/// use std::time::Duration;
///
/// # async fn run() {
/// let config = RetryConfig {
///     max_retries: 3,
///     initial_backoff: Duration::from_secs(1),
///     max_backoff: Duration::from_secs(30),
///     backoff_multiplier: 2.0,
///     retry_on_status: vec![500, 502, 503],
/// };
///
/// let policy = RetryPolicy::new(&config);
/// let result = policy
///     .execute(|| async {
///         // Operation that might fail
///         Ok::<_, Error>(42)
///     })
///     .await;
/// # let _ = result;
/// # }
/// ```
/// The least wait before honoring a `Retry-After` of zero or a past date.
const MIN_RETRY_AFTER: Duration = Duration::from_millis(100);

#[derive(Clone, Debug)]
pub struct RetryPolicy {
    config: RetryConfig,
}

impl RetryPolicy {
    /// Creates a new retry policy with the given configuration.
    pub fn new(config: &RetryConfig) -> Self {
        Self {
            config: config.clone(),
        }
    }

    /// Executes the given operation with exponential backoff retry logic.
    ///
    /// # Arguments
    /// * `f` - Async function that returns `Result<T>`
    ///
    /// # Returns
    /// * `Ok(T)` - If operation succeeds
    /// * `Err(Error)` - If all retries exhausted or error is non-retryable
    pub async fn execute<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.execute_until(None, f).await
    }

    /// As [`execute`](Self::execute), but never waits past `deadline`: a
    /// retry that could not start before it returns the error that asked
    /// for it. A rate limit whose `Retry-After` outlasts the caller's
    /// deadline is then reported as the rate limit it is, not as the
    /// timeout the wait would have become.
    pub async fn execute_until<F, Fut, T>(
        &self,
        deadline: Option<tokio::time::Instant>,
        f: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.execute_until_recording(deadline, &parking_lot::Mutex::new(None), f)
            .await
    }

    /// As [`execute_until`](Self::execute_until), and each error it retries
    /// over is moved into `last_failure` before the wait, replacing the one
    /// before. A caller that drops this future at its deadline can then
    /// still say what the last finished attempt failed with.
    pub(crate) async fn execute_until_recording<F, Fut, T>(
        &self,
        deadline: Option<tokio::time::Instant>,
        last_failure: &parking_lot::Mutex<Option<Error>>,
        mut f: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mut retries = 0;

        loop {
            match f().await {
                Ok(result) => {
                    if retries > 0 {
                        metrics::counter!(
                            crate::metrics::RETRY_ATTEMPTS_TOTAL,
                            "outcome" => "succeeded",
                        )
                        .increment(retries as u64);
                    }
                    return Ok(result);
                }
                Err(error) => {
                    if !self.should_retry(&error, retries) {
                        debug!(
                            "Not retrying (attempt {} of {})",
                            retries, self.config.max_retries
                        );
                        // Attribute any retries we *did* make to the
                        // exhausted bucket — if `retries == 0` this is
                        // a first-attempt non-retryable error and we
                        // record nothing.
                        if retries > 0 {
                            metrics::counter!(
                                crate::metrics::RETRY_ATTEMPTS_TOTAL,
                                "outcome" => "exhausted",
                            )
                            .increment(retries as u64);
                        }
                        return Err(error);
                    }

                    // Check for explicit Retry-After header (takes precedence).
                    // A zero value indicates no explicit delay (headerless 429)
                    // and falls back to exponential backoff with full jitter.
                    let delay =
                        if let Some(retry_after) = error.retry_after().filter(|d| !d.is_zero()) {
                            debug!(
                                "Rate limited by server, waiting {}s (attempt {}/{})",
                                retry_after.as_secs(),
                                retries + 1,
                                self.config.max_retries
                            );
                            retry_after.max(MIN_RETRY_AFTER)
                        } else {
                            let delay = self.calculate_backoff(retries);
                            debug!(
                                "Retrying in {:?} (attempt {}/{})",
                                delay,
                                retries + 1,
                                self.config.max_retries
                            );
                            delay
                        };

                    if deadline.is_some_and(|d| {
                        d.saturating_duration_since(tokio::time::Instant::now()) <= delay
                    }) {
                        debug!("Retry would outlast the caller's deadline; giving up");
                        if retries > 0 {
                            metrics::counter!(
                                crate::metrics::RETRY_ATTEMPTS_TOTAL,
                                "outcome" => "exhausted",
                            )
                            .increment(retries as u64);
                        }
                        return Err(error);
                    }
                    *last_failure.lock() = Some(error);
                    tokio::time::sleep(delay).await;
                    retries += 1;
                }
            }
        }
    }

    /// Determines if an error should be retried based on error type and attempt count.
    fn should_retry(&self, error: &Error, retries: u32) -> bool {
        // Check retry budget first
        if retries >= self.config.max_retries {
            return false;
        }

        match error {
            // Retry on specific HTTP status codes
            Error::Http { status, .. } | Error::Broker { status, .. } => {
                self.config.retry_on_status.contains(&status.as_u16())
            }
            Error::RateLimit { .. } => self.config.retry_on_status.contains(&429),
            // Use generic retryability for other error types
            _ => error.is_retryable(),
        }
    }

    /// Calculates the exponential backoff delay with full jitter for the given retry attempt.
    ///
    /// Uses the "Full Jitter" algorithm recommended by AWS:
    /// `sleep = random_between(0, min(cap, base * 2^attempt))`
    ///
    /// This provides better spread of retry storms compared to equal jitter or no jitter.
    /// See: https://aws.amazon.com/blogs/architecture/exponential-backoff-and-jitter/
    ///
    /// # Arguments
    /// * `attempt` - The zero-indexed retry attempt number
    fn calculate_backoff(&self, attempt: u32) -> Duration {
        let multiplier = self.config.backoff_multiplier;
        let initial = self.config.initial_backoff.as_secs_f64();
        let max_secs = self.config.max_backoff.as_secs_f64();
        if !multiplier.is_finite()
            || multiplier < 0.0
            || !initial.is_finite()
            || initial <= 0.0
            || !max_secs.is_finite()
            || max_secs <= 0.0
        {
            return Duration::ZERO;
        }

        // Calculate exponential: initial * (multiplier ^ attempt)
        let exp = multiplier.powi(i32::try_from(attempt).unwrap_or(i32::MAX));
        let base_delay = initial * exp;

        // Cap at max_backoff (guarding against overflow / NaN).
        let capped_delay = if base_delay.is_finite() {
            base_delay.min(max_secs)
        } else {
            max_secs
        };
        if !capped_delay.is_finite() || capped_delay <= 0.0 {
            return Duration::ZERO;
        }

        // Apply full jitter: random value between 0 and calculated delay
        // This prevents thundering herd by spreading retries across the interval
        let mut rng = rand::rng();
        let jittered_secs = rng.random_range(0.0..=capped_delay);

        Duration::from_secs_f64(jittered_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RetryConfig;

    /// Test successful retry after transient failures.
    #[tokio::test]
    async fn test_retry_on_retryable_error() {
        let config = RetryConfig {
            max_retries: 3,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(100),
            backoff_multiplier: 2.0,
            retry_on_status: vec![500, 502, 503],
        };

        let policy = RetryPolicy::new(&config);
        let mut attempts = 0;

        let result: Result<i32> = policy
            .execute(|| {
                attempts += 1;
                async move {
                    if attempts < 3 {
                        // Use ConnectionClosed which is a retryable error
                        Err(Error::ConnectionClosed)
                    } else {
                        Ok(42)
                    }
                }
            })
            .await;

        assert!(result.is_ok(), "Should succeed after retries");
        assert_eq!(attempts, 3, "Should attempt 3 times");
    }

    /// Test that non-retryable errors fail immediately.
    #[tokio::test]
    async fn test_no_retry_on_non_retryable_error() {
        let config = RetryConfig::default();
        let policy = RetryPolicy::new(&config);
        let mut attempts = 0;

        let result: Result<i32> = policy
            .execute(|| {
                attempts += 1;
                async move { Err(Error::InvalidParameter("bad param".to_string())) }
            })
            .await;

        assert!(
            result.is_err(),
            "Should fail immediately for invalid parameter"
        );
        assert_eq!(attempts, 1, "Should only attempt once");
    }

    /// Test that max retries are respected.
    #[tokio::test]
    async fn test_max_retries_respected() {
        let config = RetryConfig {
            max_retries: 2,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(10),
            backoff_multiplier: 2.0,
            retry_on_status: vec![500, 502, 503],
        };

        let policy = RetryPolicy::new(&config);
        let mut attempts = 0;

        let result: Result<i32> = policy
            .execute(|| {
                attempts += 1;
                async move {
                    // Always fail with a retryable error
                    Err(Error::ConnectionClosed)
                }
            })
            .await;

        assert!(result.is_err(), "Should fail after max retries");
        assert_eq!(attempts, 3, "Should attempt initial + 2 retries = 3 total");
    }

    fn http(attempt: u32) -> Error {
        Error::Http {
            status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
            message: format!("attempt {attempt}"),
        }
    }

    /// Each error retried over is handed to the slot, the latest replacing
    /// the one before, so a caller that drops the call at its deadline can
    /// still read the last attempt that finished.
    #[tokio::test(start_paused = true)]
    async fn test_retried_errors_are_recorded_for_the_deadline() {
        let policy = RetryPolicy::new(&RetryConfig {
            max_retries: 5,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(10),
            backoff_multiplier: 1.0,
            retry_on_status: vec![503],
        });
        let last_failure = parking_lot::Mutex::new(None);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut attempts = 0;

        let result = tokio::time::timeout_at(
            deadline,
            policy.execute_until_recording(Some(deadline), &last_failure, || {
                attempts += 1;
                let attempt = attempts;
                async move {
                    if attempt < 3 {
                        Err::<i32, _>(http(attempt))
                    } else {
                        std::future::pending().await
                    }
                }
            }),
        )
        .await;

        assert!(result.is_err(), "the third attempt is still in flight");
        let recorded = last_failure.lock().take();
        assert!(
            matches!(&recorded, Some(Error::Http { message, .. }) if message == "attempt 2"),
            "{recorded:?}"
        );
    }

    /// A retry that would outlast the deadline is not started: the error
    /// that asked for it comes back itself, and the slot stays empty.
    #[tokio::test(start_paused = true)]
    async fn test_giving_up_before_the_deadline_returns_the_error_itself() {
        let policy = RetryPolicy::new(&RetryConfig::default());
        let last_failure = parking_lot::Mutex::new(None);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);

        let result: Result<i32> = policy
            .execute_until_recording(Some(deadline), &last_failure, || async {
                Err(Error::RateLimit { retry_after: 60 })
            })
            .await;

        assert!(matches!(result, Err(Error::RateLimit { retry_after: 60 })));
        assert!(last_failure.lock().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn test_huge_retry_after_does_not_overflow_deadline() {
        let policy = RetryPolicy::new(&RetryConfig::default());
        let last_failure = parking_lot::Mutex::new(None);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);

        let result: Result<i32> = policy
            .execute_until_recording(Some(deadline), &last_failure, || async {
                Err(Error::RateLimit {
                    retry_after: u64::MAX,
                })
            })
            .await;

        assert!(matches!(
            result,
            Err(Error::RateLimit {
                retry_after: u64::MAX
            })
        ));
    }

    #[test]
    fn calculate_backoff_guards_non_finite_and_overflow() {
        for multiplier in [f64::NAN, f64::INFINITY, -1.0] {
            let policy = RetryPolicy::new(&RetryConfig {
                backoff_multiplier: multiplier,
                initial_backoff: Duration::from_millis(10),
                max_backoff: Duration::from_secs(5),
                ..Default::default()
            });
            assert_eq!(policy.calculate_backoff(3), Duration::ZERO);
        }
        let policy = RetryPolicy::new(&RetryConfig {
            backoff_multiplier: 10.0,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_secs(2),
            ..Default::default()
        });
        assert!(policy.calculate_backoff(u32::MAX) <= Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn headerless_rate_limit_honors_retry_on_status_and_uses_backoff() {
        let no_429 = RetryPolicy::new(&RetryConfig {
            max_retries: 3,
            retry_on_status: vec![500, 503],
            ..Default::default()
        });
        let mut attempts = 0;
        let _ = no_429
            .execute(|| {
                attempts += 1;
                async move { Err::<(), _>(Error::RateLimit { retry_after: 0 }) }
            })
            .await;
        assert_eq!(attempts, 1);

        let with_429 = RetryPolicy::new(&RetryConfig {
            max_retries: 2,
            initial_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(100),
            backoff_multiplier: 2.0,
            retry_on_status: vec![429],
        });
        let mut attempts = 0;
        let res = with_429
            .execute(|| {
                attempts += 1;
                async move {
                    if attempts == 1 {
                        Err(Error::RateLimit { retry_after: 0 })
                    } else {
                        Ok(99)
                    }
                }
            })
            .await;
        assert_eq!(res.unwrap(), 99);
        assert_eq!(attempts, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_cutoff_emits_exhausted_metric_after_retries() {
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct Count(Mutex<u64>);
        struct Fn(Arc<Count>);
        impl metrics::CounterFn for Fn {
            fn increment(&self, value: u64) {
                *self.0.0.lock().unwrap() += value;
            }
            fn absolute(&self, value: u64) {
                *self.0.0.lock().unwrap() = value;
            }
        }
        struct Rec(Arc<Count>);
        impl metrics::Recorder for Rec {
            fn describe_counter(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_gauge(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_histogram(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn register_counter(
                &self,
                key: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                if key.to_string().contains("exhausted") {
                    metrics::Counter::from_arc(Arc::new(Fn(self.0.clone())))
                } else {
                    metrics::Counter::noop()
                }
            }
            fn register_gauge(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                metrics::Gauge::noop()
            }
            fn register_histogram(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }
        let policy = RetryPolicy::new(&RetryConfig {
            max_retries: 5,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(10),
            backoff_multiplier: 1.0,
            retry_on_status: vec![429, 503],
        });
        let count = Arc::new(Count::default());
        let rec = Rec(count.clone());
        let guard = metrics::set_default_local_recorder(&rec);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let mut attempts = 0;
        let err = policy
            .execute_until(Some(deadline), || {
                attempts += 1;
                async move {
                    if attempts == 1 {
                        Err::<(), _>(Error::Http {
                            status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
                            message: "first".into(),
                        })
                    } else {
                        Err(Error::RateLimit { retry_after: 60 })
                    }
                }
            })
            .await
            .unwrap_err();
        drop(guard);
        assert!(matches!(err, Error::RateLimit { retry_after: 60 }));
        assert_eq!(*count.0.lock().unwrap(), 1);
    }
}
