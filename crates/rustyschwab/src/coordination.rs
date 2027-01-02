//! Coordination contract for local workers or a deployment-owned remote service.
use crate::{
    error::{Error, Result},
    storage::{StateDatabase, sql},
};
use async_trait::async_trait;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const SELECT_LEASE: &str = "SELECT owner,epoch,expires_at FROM leases WHERE resource=?1";
const UPSERT_LEASE: &str = "INSERT INTO leases VALUES(?1,?2,?3,?4) \
     ON CONFLICT(resource) DO UPDATE SET owner=excluded.owner,epoch=excluded.epoch,\
     expires_at=excluded.expires_at";
/// Extends a lease only while the caller still holds the current epoch, and
/// the clock has not moved back past it (see [`MAX_TTL`]).
const RENEW_LEASE: &str = "UPDATE leases SET expires_at=?1 \
     WHERE resource=?2 AND owner=?3 AND epoch=?4 AND expires_at>?5 AND expires_at<=?6";
const RELEASE_LEASE: &str =
    "UPDATE leases SET expires_at=0 WHERE resource=?1 AND owner=?2 AND epoch=?3";
const SELECT_LEASE_HELD: &str = "SELECT EXISTS(SELECT 1 FROM leases \
     WHERE resource=?1 AND owner=?2 AND epoch=?3 AND expires_at>?4 AND expires_at<=?5)";

/// The longest lease a store grants. An expiry further ahead than this was
/// written before the clock moved back, so the lease is treated as neither
/// held nor free: fail closed, as [`Coordinator::quota`] does.
const MAX_TTL: Duration = Duration::from_secs(300);

fn clock_moved_back() -> Error {
    Error::Storage("Clock moved backwards; lease state is not trustworthy".into())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    pub resource: String,
    pub owner: String,
    pub epoch: u64,
    pub expires_at: i64,
}
/// Whether `lease` is still the live owner of its resource in this state file
/// when its clock reads `now` (ms since the epoch). Dispatch fences call this
/// inside the same transaction as the write they guard so ownership cannot
/// lapse between the check and the commit.
pub(crate) fn lease_held(c: &rusqlite::Connection, lease: &Lease, now: i64) -> Result<bool> {
    // Epochs are allocated from an SQLite integer, so one that does not fit
    // was never issued by this store.
    let Ok(epoch) = i64::try_from(lease.epoch) else {
        return Ok(false);
    };
    c.query_row(
        SELECT_LEASE_HELD,
        params![
            lease.resource,
            lease.owner,
            epoch,
            now,
            now + MAX_TTL.as_millis() as i64
        ],
        |r| r.get(0),
    )
    .map_err(sql)
}
#[async_trait]
pub trait Coordinator: std::fmt::Debug + Send + Sync {
    /// Atomically reserve quota or return the minimum wait before retrying.
    async fn quota(&self, key: &str, rps: u32, burst: u32) -> Result<Duration>;
    async fn acquire(&self, resource: &str, owner: &str, ttl: Duration) -> Result<Lease>;
    async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<Lease>;
    async fn release(&self, lease: &Lease) -> Result<()>;
    async fn valid(&self, lease: &Lease) -> Result<bool>;
}
fn expiry(now: i64, ttl: Duration) -> Result<i64> {
    if ttl < Duration::from_secs(1) || ttl > MAX_TTL {
        return Err(Error::InvalidParameter(
            "Lease TTL must be between 1 and 300 seconds".into(),
        ));
    }
    Ok(now + ttl.as_millis() as i64)
}
#[async_trait]
impl Coordinator for StateDatabase {
    async fn quota(&self, key: &str, rps: u32, burst: u32) -> Result<Duration> {
        if rps == 0 || burst == 0 {
            return Err(Error::Config("Quota must be positive".into()));
        }
        let key_owned = key.to_owned();
        let clock = self.clock().clone();
        let (wait, changed) = self
            .run_quota(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                // Track configured rate in `quota.sqlite3` so steady-state quota
                // checks never touch `StateDatabase::turn` or `state.write.lock`.
                let config: Option<(u32, u32)> = tx
                    .query_row(
                        "SELECT per_second,burst FROM quota_config WHERE key=?1",
                        [&key_owned],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(sql)?;
                let mut changed = None;
                if config != Some((rps, burst)) {
                    tx.execute(
                        "INSERT INTO quota_config VALUES(?1,?2,?3) ON CONFLICT(key) \
                         DO UPDATE SET per_second=excluded.per_second,burst=excluded.burst",
                        params![key_owned, rps, burst],
                    )
                    .map_err(sql)?;
                    if let Some((per_second, previous_burst)) = config {
                        changed = Some((per_second, previous_burst));
                    }
                }
                // The ledger is shared between processes, so it keeps wall-clock
                // times. After the clock steps back, attempts dated after now are
                // counted from now: each still counts for a whole window, so the
                // rate can only be overstated, and the waits below stay within a
                // window instead of growing with the step. Refusing instead would
                // stop every request, cancels included, until the clock caught up.
                let now = clock.now().as_millisecond();
                let ahead = tx
                    .execute(
                        "UPDATE quota SET at=?2 WHERE key=?1 AND at>?2",
                        params![key_owned, now],
                    )
                    .map_err(sql)?;
                if ahead > 0 {
                    tracing::warn!(
                        attempts = ahead,
                        "The clock moved backwards; request attempts dated after now are counted from now"
                    );
                }
                tx.execute(
                    "DELETE FROM quota WHERE key=?1 AND at<=?2",
                    params![key_owned, now - 60000],
                )
                .map_err(sql)?;
                // A rolling second cap and a rolling minute cap count actual
                // attempts. A request may go once each window holds fewer
                // attempts than its cap, so the wait lasts until enough of the
                // oldest have left the window. That is usually the oldest alone,
                // but after the clock steps back a window can hold more than its
                // cap, all counted from now.
                let until_below = |window: i64, cap: i64| -> Result<i64> {
                    let since = now - window;
                    let held: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM quota WHERE key=?1 AND at>?2",
                            params![key_owned, since],
                            |r| r.get(0),
                        )
                        .map_err(sql)?;
                    if held < cap {
                        return Ok(0);
                    }
                    let leaves: i64 = tx
                        .query_row(
                            "SELECT at FROM quota WHERE key=?1 AND at>?2 ORDER BY at LIMIT 1 OFFSET ?3",
                            params![key_owned, since, held - cap],
                            |r| r.get(0),
                        )
                        .map_err(sql)?;
                    Ok(leaves + window - now)
                };
                let wait = until_below(60000, i64::from(rps) * 60)?
                    .max(until_below(1000, i64::from(burst))?);
                if wait == 0 {
                    tx.execute("INSERT INTO quota VALUES(?1,?2)", params![key_owned, now])
                        .map_err(sql)?;
                }
                tx.commit().map_err(sql)?;
                Ok((Duration::from_millis(wait.max(0) as u64), changed))
            })
            .await?;
        if let Some((per_second, previous_burst)) = changed {
            tracing::warn!(
                per_second,
                burst = previous_burst,
                new_per_second = rps,
                new_burst = burst,
                "Credential request quota changed"
            );
            // Audit to the main StateDatabase only when `(rps, burst)` actually changed.
            self.write(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                crate::storage::audit(
                    &tx,
                    "quota_config_changed",
                    "quota",
                    &serde_json::json!({
                        "from": {"per_second": per_second, "burst": previous_burst},
                        "to": {"per_second": rps, "burst": burst},
                    }),
                )?;
                tx.commit().map_err(sql)
            })
            .await?;
        }
        if self.cached_quota_config(key) != Some((rps, burst)) {
            self.remember_quota_config(key.to_owned(), (rps, burst));
        }
        Ok(wait)
    }
    async fn acquire(&self, resource: &str, owner: &str, ttl: Duration) -> Result<Lease> {
        let resource = resource.to_owned();
        let owner = owner.to_owned();
        let clock = self.clock().clone();
        self.write(move |c| {
            let tx = c
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(sql)?;
            let now = clock.now().as_millisecond();
            let expires_at = expiry(now, ttl)?;
            let old: Option<(String, i64, i64)> = tx
                .query_row(SELECT_LEASE, [&resource], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()
                .map_err(sql)?;
            if old
                .as_ref()
                .is_some_and(|(_, _, until)| *until > now + MAX_TTL.as_millis() as i64)
            {
                return Err(clock_moved_back());
            }
            // The same owner asking again (its earlier reply was lost)
            // gets its live lease back, extended, rather than waiting on
            // itself.
            if let Some((holder, epoch, until)) = &old
                && *until > now
            {
                if *holder != owner {
                    return Err(Error::LeaseBusy);
                }
                tx.execute(UPSERT_LEASE, params![resource, owner, epoch, expires_at])
                    .map_err(sql)?;
                tx.commit().map_err(sql)?;
                return Ok(Lease {
                    resource,
                    owner,
                    epoch: u64::try_from(*epoch)
                        .map_err(|_| Error::Storage("Stored lease epoch is negative".into()))?,
                    expires_at,
                });
            }
            let epoch = match old {
                Some((_, epoch, _)) => epoch
                    .checked_add(1)
                    .ok_or_else(|| Error::Storage("Lease epoch overflow".into()))?,
                None => 1,
            };
            tx.execute(UPSERT_LEASE, params![resource, owner, epoch, expires_at])
                .map_err(sql)?;
            tx.commit().map_err(sql)?;
            Ok(Lease {
                resource,
                owner,
                epoch: u64::try_from(epoch)
                    .map_err(|_| Error::Storage("Stored lease epoch is negative".into()))?,
                expires_at,
            })
        })
        .await
    }
    async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<Lease> {
        let mut lease = lease.clone();
        let clock = self.clock().clone();
        self.write(move |c| {
            let now = clock.now().as_millisecond();
            let expires_at = expiry(now, ttl)?;
            let epoch = i64::try_from(lease.epoch).map_err(|_| Error::OwnershipLost)?;
            let renewed = c
                .execute(
                    RENEW_LEASE,
                    params![
                        expires_at,
                        lease.resource,
                        lease.owner,
                        epoch,
                        now,
                        now + MAX_TTL.as_millis() as i64
                    ],
                )
                .map_err(sql)?;
            if renewed != 1 {
                return Err(Error::OwnershipLost);
            }
            lease.expires_at = expires_at;
            Ok(lease)
        })
        .await
    }
    async fn release(&self, lease: &Lease) -> Result<()> {
        let lease = lease.clone();
        self.write(move |c| {
            let Ok(epoch) = i64::try_from(lease.epoch) else {
                return Ok(());
            };
            c.execute(RELEASE_LEASE, params![lease.resource, lease.owner, epoch])
                .map_err(sql)?;
            Ok(())
        })
        .await
    }
    async fn valid(&self, lease: &Lease) -> Result<bool> {
        let lease = lease.clone();
        let clock = self.clock().clone();
        self.run(move |c| lease_held(c, &lease, clock.now().as_millisecond()))
            .await
    }
}

const LEASE_TTL: Duration = Duration::from_secs(30);
const RENEW_EVERY: Duration = Duration::from_secs(5);
/// Longer than SQLite's five-second busy timeout, so lock contention at that
/// boundary is not mistaken for a store that stopped answering.
const RENEW_WITHIN: Duration = Duration::from_secs(8);

/// Holds and renews ownership while an operation is running. Lease loss cancels
/// the operation; a broker write already in flight still requires reconciliation.
pub struct LeaseSession {
    lease: Lease,
    lost: tokio::sync::watch::Receiver<bool>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    closed: Option<tokio::sync::oneshot::Receiver<()>>,
}
impl std::fmt::Debug for LeaseSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseSession")
            .field("lease", &self.lease)
            .field("lost", &*self.lost.borrow())
            .finish_non_exhaustive()
    }
}
impl LeaseSession {
    /// Take the lease now or fail with [`Error::LeaseBusy`]: for a standby
    /// that should not wait on a live owner (the stream).
    pub async fn acquire(backend: std::sync::Arc<dyn Coordinator>, resource: &str) -> Result<Self> {
        let lease = backend
            .acquire(resource, &uuid::Uuid::new_v4().to_string(), LEASE_TTL)
            .await?;
        Ok(Self::hold(backend, lease))
    }

    /// Take the lease, waiting while another operation holds it (in this
    /// process or another sharing the state file) for at most `wait`.
    /// Submissions serialize on the credential's lease this way instead of
    /// failing because a concurrent one, possibly for another account, was
    /// mid-flight. Only [`Error::LeaseBusy`] is waited out.
    pub async fn acquire_waiting(
        backend: std::sync::Arc<dyn Coordinator>,
        resource: &str,
        wait: Duration,
    ) -> Result<Self> {
        let owner = uuid::Uuid::new_v4().to_string();
        let deadline = tokio::time::Instant::now() + wait;
        // A holder keeps the lease for a broker round trip, and each attempt
        // is a write transaction on the state file the holder is also
        // using: back off from 20–40 ms to 100–200 ms between attempts.
        let mut base = 20u64;
        loop {
            match backend.acquire(resource, &owner, LEASE_TTL).await {
                Ok(lease) => return Ok(Self::hold(backend, lease)),
                Err(Error::LeaseBusy) if tokio::time::Instant::now() < deadline => {
                    // Jitter keeps waiters from retrying in lockstep.
                    let pause = Duration::from_millis(base + rand::random::<u64>() % base);
                    base = (base * 2).min(100);
                    tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + pause))
                        .await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn hold(backend: std::sync::Arc<dyn Coordinator>, lease: Lease) -> Self {
        let ttl = LEASE_TTL;
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let (lost_tx, lost) = tokio::sync::watch::channel(false);
        let (closed_tx, closed) = tokio::sync::oneshot::channel();
        let mut held = lease.clone();
        let mut owned = true;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    _ = tokio::time::sleep(RENEW_EVERY) => {
                        let renewal = tokio::time::timeout(RENEW_WITHIN, backend.renew(&held, ttl))
                            .await;
                        match renewal {
                            Ok(Ok(renewed)) => {
                                held = renewed;
                            }
                            // The store answered: the lease is gone. Never release it.
                            Ok(Err(Error::OwnershipLost)) => {
                                owned = false;
                                let _ = lost_tx.send(true);
                                break;
                            }
                            // The store did not answer, in time or at all
                            // (a busy lock, a dropped connection). The
                            // renewal may still commit (blocking SQLite
                            // work outlives a dropped future), so ask before
                            // giving up: an unconfirmed lease is treated as
                            // lost, and never released, since it may belong
                            // to a successor.
                            Ok(Err(_)) | Err(_) => {
                                let held_now = tokio::time::timeout(RENEW_WITHIN, backend.valid(&held))
                                    .await;
                                if !matches!(held_now, Ok(Ok(true))) {
                                    let _ = lost_tx.send(true);
                                    let _ = closed_tx.send(());
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            if owned {
                let _ = tokio::time::timeout(RENEW_WITHIN, backend.release(&held)).await;
            }
            let _ = closed_tx.send(());
        });
        Self {
            lease,
            lost,
            stop: Some(stop),
            closed: Some(closed),
        }
    }
    pub fn lease(&self) -> &Lease {
        &self.lease
    }
    pub async fn run<T>(
        &mut self,
        future: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        if *self.lost.borrow() {
            return Err(Error::OwnershipLost);
        }
        let result = tokio::select! {
            result = future => result,
            _ = self.lost.changed() => Err(Error::OwnershipLost),
        };
        self.stop.take();
        if let Some(closed) = self.closed.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), closed).await;
        }
        result
    }
}
impl Drop for LeaseSession {
    fn drop(&mut self) {
        self.stop.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lease written before the clock moved back expires further ahead
    /// than any TTL allows: it is neither held nor free, as with quota.
    #[tokio::test]
    async fn a_lease_from_before_a_backward_clock_jump_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let db = StateDatabase::new(dir.path().join("state.json"));
        let lease = db
            .acquire("stream", "a", Duration::from_secs(10))
            .await
            .unwrap();
        // As if the clock had just moved back an hour.
        let resource = lease.resource.clone();
        db.run(move |c| {
            c.execute(
                "UPDATE leases SET expires_at=expires_at+3600000 WHERE resource=?1",
                [resource],
            )
            .map_err(sql)?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(!db.valid(&lease).await.unwrap());
        assert!(db.renew(&lease, Duration::from_secs(10)).await.is_err());
        assert!(matches!(
            db.acquire("stream", "b", Duration::from_secs(10)).await,
            Err(Error::Storage(_))
        ));
    }

    #[tokio::test]
    async fn lease_epoch_overflow_and_try_from_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let db = StateDatabase::new(dir.path().join("state.json"));
        let mut lease = db
            .acquire("res", "a", Duration::from_secs(10))
            .await
            .unwrap();
        lease.epoch = u64::MAX;
        assert!(matches!(
            db.renew(&lease, Duration::from_secs(10)).await,
            Err(Error::OwnershipLost)
        ));
        db.release(&lease).await.unwrap();
        db.write(|c| {
            c.execute(
                "UPDATE leases SET epoch=?1, expires_at=0 WHERE resource='res'",
                [i64::MAX],
            )
            .map_err(sql)?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(matches!(
            db.acquire("res", "b", Duration::from_secs(10)).await,
            Err(Error::Storage(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn lease_session_updates_held_on_renew_and_skips_release_on_ownership_lost() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        #[derive(Debug)]
        struct MockCoord {
            seen_expiries: parking_lot::Mutex<Vec<i64>>,
            releases: AtomicUsize,
        }
        #[async_trait]
        impl Coordinator for MockCoord {
            async fn quota(&self, _: &str, _: u32, _: u32) -> Result<Duration> {
                Ok(Duration::ZERO)
            }
            async fn acquire(&self, resource: &str, owner: &str, _: Duration) -> Result<Lease> {
                Ok(Lease {
                    resource: resource.into(),
                    owner: owner.into(),
                    epoch: 1,
                    expires_at: 100,
                })
            }
            async fn renew(&self, lease: &Lease, _: Duration) -> Result<Lease> {
                let mut seen = self.seen_expiries.lock();
                seen.push(lease.expires_at);
                if seen.len() == 1 {
                    let mut renewed = lease.clone();
                    renewed.expires_at = 200;
                    Ok(renewed)
                } else {
                    Err(Error::OwnershipLost)
                }
            }
            async fn release(&self, _: &Lease) -> Result<()> {
                self.releases.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn valid(&self, _: &Lease) -> Result<bool> {
                Ok(false)
            }
        }
        let backend = std::sync::Arc::new(MockCoord {
            seen_expiries: parking_lot::Mutex::new(Vec::new()),
            releases: AtomicUsize::new(0),
        });
        let mut session = LeaseSession::acquire(backend.clone(), "res").await.unwrap();
        let res = session
            .run(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(())
            })
            .await;
        assert!(matches!(res, Err(Error::OwnershipLost)));
        assert_eq!(*backend.seen_expiries.lock(), vec![100, 200]);
        assert_eq!(backend.releases.load(Ordering::SeqCst), 0);
    }
}
