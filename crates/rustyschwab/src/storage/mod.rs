//! Private, transactional local state. SQLite files must be on a local filesystem.
//!
//! A [`StateDatabase`] validates and migrates its file once, on first use, and
//! then serves operations from a small pool of open connections. Clones share
//! the pool; a second handle on the same path is a separate opener, so
//! cross-process safety comes from SQLite's WAL locking, not from this type.
//!
//! # Writers take turns
//!
//! SQLite lets one connection write at a time, and a connection that finds
//! the write lock taken can only poll for it, sleeping longer the longer it
//! has waited (its busy handler, up to 100 ms between attempts). SQLite
//! promises no order among waiters, and a writer that commits and asks again
//! at once is nearly always first back, so one busy writer can keep another
//! out until its timeout. `StateDatabase::write` therefore makes writers
//! take turns. Those on one handle queue in the order they asked, and the one
//! at the head locks the file `state.write.lock`, beside `state.sqlite3`, for
//! the length of its transaction. Other handles, in this process or another,
//! wait for that lock in the operating system (`flock`, or `LockFileEx` on
//! Windows), which wakes a waiter when it is released instead of leaving it to
//! poll. The wait is best effort in order: `flock` does not promise to serve
//! waiters first come, first served. The operating system releases the lock
//! when its holder exits or crashes. A write whose turn has not come within
//! five seconds, or whose caller gave up first, fails with
//! [`Error::StateBusy`] and never runs: nothing was written, and the same
//! call can be made again.
//!
//! A writer first tries for the lock where a blocking task runs. If another
//! handle or process holds it, the wait goes to a thread of its own per
//! handle, outside Tokio's blocking pool (see `lock_thread`).
//!
//! The lock file orders only writers that use it. One that does not (an
//! earlier release of the SDK, the `sqlite3` shell) is waited for through
//! SQLite's busy timeout, as before.
//!
//! # Opening
//!
//! A new file is built whole in a private temporary file beside it
//! (`state.sqlite3.<random>.tmp`): created as private as the state file will
//! be, filled with the schema in one transaction without a journal or a
//! flush, switched to WAL mode, closed, flushed once, and moved into place
//! with a rename that fails if the name is taken. A crash at any point leaves
//! no state file or a complete one, never a partial one, and two openers that
//! create it at the same moment need no lock: the one whose move fails
//! discards its copy and opens the other's. A crash while building leaves its
//! temporary file behind; the next opener removes those that are more than an
//! hour old.
//!
//! An existing file that is behind (it needs a migration, or the import of a
//! legacy journal) is prepared under a second lock file, `state.init.lock`, so
//! that two openers, in this process or another, cannot race the migration. A
//! file that is already current is opened without it. An operator's repair of a
//! file that does not open (`repair_order_ids`) takes the lock as an opener
//! does. An opener that finds the lock taken waits for it like a writer waits
//! for its turn: in the operating system, on the handle's lock thread, for at
//! most five seconds from when the wait starts, and the wait ends sooner if its
//! caller drops the future (a caller's deadline, `tokio::time::timeout` around
//! the call, does that). The lock thread gives the lock back as soon as it is
//! granted to a request that was dropped. When the five seconds run out the
//! call fails with [`Error::StateBusy`] and nothing has been written. The wait
//! for the turn to write starts only once opening is done, with its own five
//! seconds. The constructor (`StateDatabase::open`, which `SchwabClient::new`
//! calls) has no future to drop: it polls for the lock on the calling thread
//! for at most five seconds.
//!
//! These waits are for locks that may not be released, such as one another
//! process holds. An opener that finds another on its own handle already
//! building the file waits for that work to finish, as it would for any work
//! under way.
use crate::clock::Clock;
use crate::error::{Error, Result};
use rusqlite::{Connection, backup::Progress};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::Duration,
};

/// Connections kept open per database. Writers take turns (see the module
/// documentation), so a small pool bounds blocking threads without starving
/// readers or backups.
const POOL_SIZE: usize = 4;
/// How long a write waits for its turn before failing with
/// [`Error::StateBusy`], and how long a connection waits for a lock held
/// outside the turn order before SQLite fails it with `database is locked`.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest an opener waits for the init lock, counted from when it starts
/// waiting: for the synchronous constructor (`StateDatabase::open`, which
/// `SchwabClient::new` calls, and which has no future to drop) and for the
/// async path (`run`, `write`), where the caller can end the wait sooner by
/// dropping the future. Past it they fail with [`Error::StateBusy`].
const INIT_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// How old a temporary file left by a crash while building a new state file
/// must be before an opener removes it. A build takes a second or two, even on
/// a slow disk, so nothing that old has an owner.
const STALE_BUILD_AGE: Duration = Duration::from_secs(60 * 60);

/// How long a successful `BEGIN IMMEDIATE` write-lock probe is reused by
/// [`StateDatabase::healthcheck`] so frequent `/readyz` probes do not contend
/// with order writes.
const WRITE_HEALTHCHECK_TTL: Duration = Duration::from_secs(5);

/// Tables created by the baseline migration. Every schema version has them,
/// and a restore refuses a backup missing any of them.
mod migrations;
use migrations::*;
pub(crate) use migrations::{audit, meta};

/// A state file opened without the init lock.
enum Opened {
    /// Current: nothing to migrate and nothing to import.
    Ready(Connection),
    /// Behind, or not what it should be: prepare it under the init lock, which
    /// also decides whether it is refused.
    Behind(Connection),
}

/// A point at which a test process, run as a child, stops as a crash would:
/// the process aborts, with no destructor run and nothing flushed. Named by
/// `RUSTYSCHWAB_TEST_CRASH_AT`. Does nothing outside the unit tests.
#[cfg(test)]
pub(crate) fn failpoint(name: &str) {
    if std::env::var("RUSTYSCHWAB_TEST_CRASH_AT").is_ok_and(|at| at == name) {
        std::process::abort();
    }
}
#[cfg(not(test))]
#[inline(always)]
pub(crate) fn failpoint(_: &str) {}

#[derive(Clone)]
pub struct StateDatabase {
    inner: Arc<Inner>,
}
struct Inner {
    path: PathBuf,
    /// Sibling SQLite file for cross-process request quota windows (`quota.sqlite3`),
    /// decoupled from `state.sqlite3`, `turn`, `write.lock`, and `F_FULLFSYNC`.
    quota_path: PathBuf,
    legacy: Option<PathBuf>,
    /// What the store dates its records by and judges their age against.
    clock: Arc<dyn Clock>,
    initialized: tokio::sync::OnceCell<()>,
    /// Openers on this handle take turns at creating or opening the file, so
    /// that the ones behind the first find it ready instead of each building
    /// one.
    opening: tokio::sync::Mutex<()>,
    slots: Arc<tokio::sync::Semaphore>,
    idle: parking_lot::Mutex<Vec<Connection>>,
    /// The turn to write. Writers on this handle queue on it in the order
    /// they asked (Tokio's mutex is fair).
    turn: Arc<tokio::sync::Mutex<()>>,
    /// Independent serialization lock for `quota.sqlite3`.
    quota_lock: Arc<tokio::sync::Mutex<()>>,
    /// Cached connection to `quota.sqlite3`.
    quota_conn: parking_lot::Mutex<Option<Connection>>,
    /// Cached `(rps, burst)` per key already persisted/audited so steady-state
    /// quota checks never touch `StateDatabase::turn`.
    quota_configs: parking_lot::Mutex<std::collections::HashMap<String, (u32, u32)>>,
    /// The write lock file, opened on first use.
    lock_file: Arc<LockFile>,
    /// Asks the handle's lock thread to wait for the write lock file, once
    /// one has been started.
    locker: parking_lot::Mutex<Option<mpsc::Sender<LockRequest>>>,
    /// When the last `BEGIN IMMEDIATE` write-lock health probe succeeded.
    last_write_healthcheck: parking_lot::Mutex<Option<tokio::time::Instant>>,
}

/// A write whose turn did not come in time: it never ran.
fn write_turn_busy() -> Error {
    Error::StateBusy(
        "the write turn did not come in time: another writer holds the state file".into(),
    )
}
/// An opener that gave up waiting for another to finish preparing the file.
fn init_busy() -> Error {
    Error::StateBusy(
        "the initialization lock was not granted in time: another opener is still preparing the state file"
            .into(),
    )
}

/// The write lock file beside a database, opened on first use. It is shared
/// by the handle's writers, one at a time: whoever holds this handle's turn.
struct LockFile {
    path: PathBuf,
    file: parking_lot::Mutex<Option<Arc<std::fs::File>>>,
}
impl LockFile {
    fn open(&self) -> Result<Arc<std::fs::File>> {
        let mut file = self.file.lock();
        if let Some(file) = file.as_ref() {
            return Ok(file.clone());
        }
        let opened = Arc::new(crate::auth::token_store::open_lock_file(&self.path)?);
        *file = Some(opened.clone());
        Ok(opened)
    }
}

/// A lock file, locked, and the turn that goes with it. Dropping it, on any
/// thread and however (a panic included), unlocks the file and then passes the
/// turn on.
///
/// The write lock file is shared by the handle's writers, who hold it in
/// turn: `owner` is its slot, and `turn` the handle's turn to write. An
/// opener's init lock file is opened for the one use and has neither.
struct HeldLock {
    file: Arc<std::fs::File>,
    owner: Option<Arc<LockFile>>,
    _turn: Option<tokio::sync::OwnedMutexGuard<()>>,
}
impl Drop for HeldLock {
    fn drop(&mut self) {
        // A file that cannot be unlocked is closed, which unlocks it, and
        // opened again for the next writer.
        if self.file.unlock().is_err()
            && let Some(owner) = &self.owner
        {
            *owner.file.lock() = None;
        }
    }
}

/// A lock file that another handle or process holds, and the turn that goes
/// with it: what a writer or an opener waits with.
struct Waiting {
    file: Arc<std::fs::File>,
    owner: Option<Arc<LockFile>>,
    turn: Option<tokio::sync::OwnedMutexGuard<()>>,
}

/// What a first, non-blocking try for a lock file came to.
enum Attempt {
    Held(HeldLock),
    Busy(Waiting),
}

/// Try once to lock `file`, without waiting.
fn try_lock_file(
    file: Arc<std::fs::File>,
    owner: Option<Arc<LockFile>>,
    turn: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> Result<Attempt> {
    match file.try_lock() {
        Ok(()) => Ok(Attempt::Held(HeldLock {
            file,
            owner,
            _turn: turn,
        })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(Attempt::Busy(Waiting { file, owner, turn })),
        Err(std::fs::TryLockError::Error(error)) => Err(Error::Io(error)),
    }
}

/// A wait for a lock file, answered on `reply`. A request
/// whose `reply` has been dropped is abandoned: its caller timed out or went
/// away, and the lock thread skips it, or unlocks at once if it was already
/// waiting for the lock.
struct LockRequest {
    waiting: Waiting,
    reply: tokio::sync::oneshot::Sender<Result<HeldLock>>,
}

/// Wait for a lock file on behalf of the handle's writers and its opener, one request
/// at a time and in the order they were made, for as long as the handle lives.
///
/// This is a thread of its own, not a task on Tokio's blocking pool, on
/// purpose. A thread blocked in `flock` or `LockFileEx` cannot be cancelled
/// without signals, which a library must not install, and another process can
/// hold the lock for as long as it likes. On the pool, such a wait would keep
/// a worker busy and make dropping the runtime wait for it; here it ends only
/// the thread's own wait, and when the lock is finally free the thread finds
/// the request abandoned and unlocks at once. Polling `try_lock` instead
/// would end the wait on time but lose the wake-up on release, and with it
/// the order that makes writers take turns. Do not move this into
/// `spawn_blocking`.
fn lock_thread(requests: mpsc::Receiver<LockRequest>) {
    for request in requests {
        let LockRequest {
            waiting: Waiting { file, owner, turn },
            reply,
        } = request;
        if reply.is_closed() {
            continue;
        }
        let answer = match file.lock() {
            Ok(()) => Ok(HeldLock {
                file,
                owner,
                _turn: turn,
            }),
            Err(error) => Err(Error::Io(error)),
        };
        // Should nobody be waiting for the answer any more, the send fails
        // and drops the lock, which unlocks the file.
        let _ = reply.send(answer);
    }
}
impl std::fmt::Debug for StateDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateDatabase")
            .field("path", &self.inner.path)
            .finish_non_exhaustive()
    }
}
pub(crate) fn sql(error: rusqlite::Error) -> Error {
    Error::Storage(error.to_string())
}
impl StateDatabase {
    /// The store at `path`, on the system's clock.
    pub fn new(path: PathBuf) -> Self {
        Self::with_clock(path, crate::clock::system())
    }
    /// The store at `path`, dating its records by `clock` and judging their
    /// age against it (see [`clock`](crate::clock)).
    pub fn with_clock(path: PathBuf, clock: Arc<dyn Clock>) -> Self {
        let (path, legacy) = if path.extension().is_some_and(|e| e == "sqlite3") {
            (path, None)
        } else {
            (
                path.with_extension("store").join("state.sqlite3"),
                Some(path),
            )
        };
        let store_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let quota_path = store_dir.join("quota.sqlite3");
        let path_for_lock = path.with_extension("write.lock");
        Self {
            inner: Arc::new(Inner {
                path,
                quota_path,
                legacy,
                clock,
                initialized: tokio::sync::OnceCell::new(),
                opening: tokio::sync::Mutex::new(()),
                slots: Arc::new(tokio::sync::Semaphore::new(POOL_SIZE)),
                idle: parking_lot::Mutex::new(Vec::with_capacity(POOL_SIZE)),
                turn: Arc::new(tokio::sync::Mutex::new(())),
                quota_lock: Arc::new(tokio::sync::Mutex::new(())),
                quota_conn: parking_lot::Mutex::new(None),
                quota_configs: parking_lot::Mutex::new(std::collections::HashMap::new()),
                lock_file: Arc::new(LockFile {
                    path: path_for_lock,
                    file: parking_lot::Mutex::new(None),
                }),
                locker: parking_lot::Mutex::new(None),
                last_write_healthcheck: parking_lot::Mutex::new(None),
            }),
        }
    }
    pub fn path(&self) -> &Path {
        &self.inner.path
    }
    /// Path to the sibling SQLite database holding cross-process request
    /// quota windows (`quota.sqlite3`), decoupled from `state.sqlite3` writes.
    pub fn quota_db_path(&self) -> PathBuf {
        self.inner.quota_path.clone()
    }
    /// The clock the store dates its records by and judges their age
    /// against.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.inner.clock
    }
    /// Validate and migrate the file on the first call; a failed
    /// initialization is retried by the next call rather than poisoning the
    /// handle. Waiting for the init lock ends after [`INIT_LOCK_TIMEOUT`],
    /// with [`Error::StateBusy`], or sooner if the future is dropped; the
    /// work of preparing the file, once this call holds the lock, runs to its
    /// end.
    async fn initialized(&self) -> Result<()> {
        if self.inner.initialized.initialized() {
            return Ok(());
        }
        // Hold `opening` through `open_unlocked()`, `prepare()`, and
        // `initialized.set(())` so concurrent openers on this handle wait
        // rather than racing each other.
        let _working = self.inner.opening.lock().await;
        if self.inner.initialized.initialized() {
            return Ok(());
        }
        let inner = self.inner.clone();
        let opened = tokio::task::spawn_blocking(move || inner.open_unlocked())
            .await
            .map_err(|_| Error::Storage("State worker failed".into()))??;
        let connection = match opened {
            Opened::Ready(connection) => connection,
            Opened::Behind(connection) => {
                let held = self.inner.lock_init().await?;
                let inner = self.inner.clone();
                tokio::task::spawn_blocking(move || inner.prepare(connection, held))
                    .await
                    .map_err(|_| Error::Storage("State worker failed".into()))??
            }
        };
        // The sync constructor may have opened it meanwhile: keep theirs.
        if self.inner.initialized.set(()).is_ok() {
            self.inner.idle.lock().push(connection);
        }
        Ok(())
    }
    /// Validate and migrate the file now, on the calling thread, so that an
    /// error in the state location surfaces to whoever builds on it and the
    /// first operation does not pay for creating the file. It has no
    /// deadline to follow, so it waits for another opener at most
    /// [`INIT_LOCK_TIMEOUT`] (five seconds) and then fails with
    /// [`Error::StateBusy`].
    pub(crate) fn open(&self) -> Result<()> {
        self.open_within(INIT_LOCK_TIMEOUT)
    }
    /// [`open`](Self::open), waiting at most `wait` for another opener.
    fn open_within(&self, wait: Duration) -> Result<()> {
        if self.inner.initialized.initialized() {
            return Ok(());
        }
        let connection = match self.inner.open_unlocked()? {
            Opened::Ready(connection) => connection,
            Opened::Behind(connection) => {
                let held = self.inner.lock_init_blocking(wait)?;
                self.inner.prepare(connection, held)?
            }
        };
        // Another caller may have opened it meanwhile: keep theirs.
        if self.inner.initialized.set(()).is_ok() {
            self.inner.idle.lock().push(connection);
        }
        Ok(())
    }
    /// Run `f` on a pooled connection from a blocking thread. The first call
    /// validates and migrates the file; a failed initialization is retried by
    /// the next call rather than poisoning the handle.
    pub async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.initialized().await?;
        let inner = self.inner.clone();
        let permit = inner
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::Storage("State worker pool closed".into()))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut connection = inner.checkout()?;
            let result = f(&mut connection);
            inner.checkin(connection);
            result
        })
        .await
        .map_err(|_| Error::Storage("State worker failed".into()))?
    }
    /// [`run`](Self::run) for an operation that writes: `f` runs once it is
    /// this handle's turn to write and no other handle or process is writing
    /// in turn (see the module documentation). If the turn has not come
    /// within five seconds, counted from when the file is open, this fails
    /// with [`Error::StateBusy`] and `f` never runs, and neither does it if the caller stops waiting first (the
    /// future is dropped); once `f` has started it runs to the end.
    pub(crate) async fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.write_within(BUSY_TIMEOUT, f).await
    }
    /// [`write`](Self::write), waiting at most `wait` for the turn once the
    /// file is open.
    async fn write_within<T: Send + 'static>(
        &self,
        wait: Duration,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.initialized().await?;
        let expiry = tokio::time::Instant::now() + wait;
        let held = self.inner.lock_for_write(expiry).await?;
        // A connection is taken only once the lock is held, so a wait for
        // the lock holds no slot. Readers never wait for the lock, so this
        // wait cannot deadlock.
        let permit = tokio::time::timeout_at(expiry, self.inner.slots.clone().acquire_owned())
            .await
            .map_err(|_| write_turn_busy())?
            .map_err(|_| Error::Storage("State worker pool closed".into()))?;
        let inner = self.inner.clone();
        let (outcome, finished) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // The caller may have stopped waiting since the lock was granted;
            // a write it no longer waits for is dropped, and `held` with it.
            if outcome.is_closed() {
                return;
            }
            let result = inner.checkout().and_then(|mut connection| {
                let result = f(&mut connection);
                inner.checkin(connection);
                drop(held);
                result
            });
            let _ = outcome.send(result);
        });
        finished
            .await
            .map_err(|_| Error::Storage("State worker failed".into()))?
    }
    /// Run `f` against the dedicated sibling `quota.sqlite3` database
    /// (`PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;`), holding only
    /// `quota_lock` and never `StateDatabase::turn` or `state.write.lock`.
    pub(crate) async fn run_quota<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.initialized().await?;
        let guard = tokio::time::timeout(BUSY_TIMEOUT, self.inner.quota_lock.clone().lock_owned())
            .await
            .map_err(|_| Error::StateBusy("the quota database lock did not come in time".into()))?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let mut connection = match inner.quota_conn.lock().take() {
                Some(connection) => connection,
                None => open_quota_connection(&inner.quota_path)?,
            };
            let result = f(&mut connection);
            if connection.is_autocommit() {
                *inner.quota_conn.lock() = Some(connection);
            }
            result
        })
        .await
        .map_err(|_| Error::Storage("Quota worker failed".into()))?
    }
    /// Return the last `(rps, burst)` recorded in memory for `key`.
    pub(crate) fn cached_quota_config(&self, key: &str) -> Option<(u32, u32)> {
        self.inner.quota_configs.lock().get(key).copied()
    }
    /// Record the latest `(rps, burst)` persisted/audited for `key`.
    pub(crate) fn remember_quota_config(&self, key: String, cfg: (u32, u32)) {
        self.inner.quota_configs.lock().insert(key, cfg);
    }
    /// Run `f` on a connection of its own to the file as it stands, under
    /// the init lock, for an operator's repair of a file that does not open
    /// (`repair_order_ids`): the file is validated as it is when opened,
    /// but its invariants are not checked, and it is neither created nor
    /// migrated. It must exist and be at this release's schema version; one
    /// that is behind is for opening, which migrates it.
    pub(crate) async fn repairing<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        // Taking the init lock creates the state directory: check first that
        // there is a file to repair.
        let path = self.inner.path.clone();
        if !tokio::fs::try_exists(&path).await? {
            return Err(Error::InvalidParameter(format!(
                "No state file at {}",
                path.display()
            )));
        }
        let held = self.inner.lock_init().await?;
        tokio::task::spawn_blocking(move || {
            let _held = held;
            crate::security::verify_file_permissions(&path)?;
            let mut connection = open_connection(&path)?;
            validate_existing(&connection)?;
            if !table_exists(&connection, "meta")?
                || schema_version(&connection)? != Some(SCHEMA_VERSION)
            {
                return Err(Error::InvalidParameter(
                    "The state file is not at this release's schema version; opening it \
                     migrates it, which makes the same repair"
                        .into(),
                ));
            }
            f(&mut connection)
        })
        .await
        .map_err(|_| Error::Storage("State worker failed".into()))?
    }
    /// Lightweight health probe for frequent readiness checks: runs a read
    /// probe (`SELECT 1` + schema version check) on every call and caches the
    /// `BEGIN IMMEDIATE` write-lock probe for `WRITE_HEALTHCHECK_TTL` (5 s).
    pub async fn healthcheck(&self) -> Result<()> {
        self.run(|c| {
            c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))
                .map_err(sql)?;
            if !table_exists(c, "meta")? || schema_version(c)? != Some(SCHEMA_VERSION) {
                return Err(Error::Storage(
                    "State database schema is missing or outdated".into(),
                ));
            }
            Ok(())
        })
        .await?;
        let needs_write_probe = self
            .inner
            .last_write_healthcheck
            .lock()
            .is_none_or(|at| at.elapsed() >= WRITE_HEALTHCHECK_TTL);
        if needs_write_probe {
            self.write_healthcheck().await?;
        }
        Ok(())
    }
    /// Uncached `BEGIN IMMEDIATE` write-lock probe against the state database.
    pub async fn write_healthcheck(&self) -> Result<()> {
        let result = self
            .write(|c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                tx.commit().map_err(sql)
            })
            .await;
        let mut last = self.inner.last_write_healthcheck.lock();
        if result.is_ok() {
            *last = Some(tokio::time::Instant::now());
        } else {
            *last = None;
        }
        result
    }
    /// Online SQLite backup. Destination must be a new file in a private directory.
    pub async fn backup(&self, destination: PathBuf) -> Result<()> {
        self.run(move |conn| {
            if destination.exists() {
                return Err(Error::InvalidParameter(
                    "Backup destination already exists".into(),
                ));
            }
            let parent = destination
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            crate::security::ensure_private_directory(parent)?;
            let mut name = destination
                .file_name()
                .ok_or_else(|| Error::InvalidParameter("Backup file name required".into()))?
                .to_os_string();
            name.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
            let temp = destination.with_file_name(name);
            let result = (|| {
                let reserved = reserve_backup_file(&temp)?;
                conn.backup("main", &temp, None::<fn(Progress)>)
                    .map_err(sql)?;
                {
                    let verify = open_connection(&temp)?;
                    verify
                        .execute_batch("PRAGMA journal_mode=DELETE;")
                        .map_err(sql)?;
                    integrity_check(&verify)?;
                    crate::reconciliation::check_stored_order_ids(&verify)?;
                }
                crate::security::verify_file_permissions(&temp)?;
                reserved.sync_all()?;
                drop(reserved);
                crate::security::rename_noclobber(&temp, &destination).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        Error::InvalidParameter("Backup destination already exists".into())
                    } else {
                        Error::Io(e)
                    }
                })?;
                crate::security::sync_directory(parent)?;
                Ok(())
            })();
            if result.is_err() {
                discard_build(&temp);
            }
            result
        })
        .await
    }
    /// Restore to a NEW state location; never overwrite a running database.
    pub async fn restore(backup: PathBuf, destination: PathBuf) -> Result<Self> {
        let target = Self::new(destination);
        let target_path = target.inner.path.clone();
        // A restore must never create or initialize its source. Validate the
        // read-only backup before creating any destination state.
        tokio::task::spawn_blocking(move || {
            crate::security::verify_file_permissions(&backup)?;
            let uri = sqlite_immutable_uri(&backup)?;
            let source = Connection::open_with_flags(
                &uri,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
            )
            .map_err(sql)?;
            integrity_check(&source)?;
            let backup_version = schema_version(&source)?;
            if !backup_version.is_some_and(|version| (1..=SCHEMA_VERSION).contains(&version)) {
                return Err(Error::Storage("Unsupported backup schema version".into()));
            }
            if !baseline_tables_present(&source)? {
                return Err(Error::Storage(
                    "Backup is missing required state tables".into(),
                ));
            }
            if target_path.exists() {
                return Err(Error::InvalidParameter(
                    "Restore destination already exists".into(),
                ));
            }
            let parent = target_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            crate::security::ensure_private_directory(parent)?;
            let mut name = target_path
                .file_name()
                .ok_or_else(|| Error::InvalidParameter("Restore file name required".into()))?
                .to_os_string();
            name.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
            let temp = target_path.with_file_name(name);
            let result = (|| {
                let reserved = reserve_backup_file(&temp)?;
                source
                    .backup("main", &temp, None::<fn(Progress)>)
                    .map_err(sql)?;
                {
                    let verify = open_connection(&temp)?;
                    verify
                        .execute_batch("PRAGMA journal_mode=DELETE;")
                        .map_err(sql)?;
                    integrity_check(&verify)?;
                    if backup_version == Some(SCHEMA_VERSION) {
                        crate::reconciliation::check_stored_order_ids(&verify)?;
                    }
                }
                crate::security::verify_file_permissions(&temp)?;
                reserved.sync_all()?;
                drop(reserved);
                crate::security::rename_noclobber(&temp, &target_path).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        Error::InvalidParameter("Restore destination already exists".into())
                    } else {
                        Error::Io(e)
                    }
                })?;
                crate::security::sync_directory(parent)?;
                Ok::<_, Error>(())
            })();
            if result.is_err() {
                discard_build(&temp);
            }
            result
        })
        .await
        .map_err(|_| Error::Storage("Restore worker failed".into()))??;
        // A backup predates whatever reached the broker since it was taken:
        // no account baseline in it may be trusted until reconciliation
        // reads the broker again (and learns the order tags it now holds).
        target
            .write(|c| {
                integrity_check(c)?;
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(sql)?;
                let accounts = tx.execute("UPDATE accounts SET valid=0", []).map_err(sql)?;
                audit(
                    &tx,
                    "state_restored",
                    "state",
                    &serde_json::json!({"invalidated_accounts": accounts}),
                )?;
                tx.commit().map_err(sql)
            })
            .await?;
        Ok(target)
    }
}
impl Inner {
    /// Wait for this handle's turn, then for the write lock file, until
    /// `expiry`. Dropping the future abandons the request.
    async fn lock_for_write(&self, expiry: tokio::time::Instant) -> Result<HeldLock> {
        let turn = tokio::time::timeout_at(expiry, self.turn.clone().lock_owned())
            .await
            .map_err(|_| write_turn_busy())?;
        // The lock is free more often than not, and a try for it is quick:
        // make it where a blocking task would run, so that a paused clock
        // (`tokio::time::pause`) waits for it as it does for any other.
        let owner = self.lock_file.clone();
        let attempt = tokio::task::spawn_blocking(move || {
            let file = owner.open()?;
            try_lock_file(file, Some(owner), Some(turn))
        })
        .await
        .map_err(|_| Error::Storage("State worker failed".into()))??;
        match attempt {
            Attempt::Held(held) => Ok(held),
            Attempt::Busy(waiting) => self.wait_for_lock(waiting, expiry, write_turn_busy).await,
        }
    }
    /// Wait on the handle's lock thread for a lock that is held elsewhere,
    /// until `expiry`, when the caller fails with `busy`. Dropping the
    /// future abandons the request.
    async fn wait_for_lock(
        &self,
        waiting: Waiting,
        expiry: tokio::time::Instant,
        busy: fn() -> Error,
    ) -> Result<HeldLock> {
        let (reply, granted) = tokio::sync::oneshot::channel();
        let stopped = || Error::Storage("State lock thread stopped".into());
        {
            let mut locker = self.locker.lock();
            if locker.is_none() {
                // A thread of our own, never `spawn_blocking`: a thread blocked
                // in `flock` cannot be cancelled without signals, which a
                // library must not install, so this wait must be somewhere
                // runtime shutdown never waits for it (see `lock_thread`).
                let (requests, receiver) = mpsc::channel();
                std::thread::Builder::new()
                    .name("rustyschwab-state-lock".into())
                    .spawn(move || lock_thread(receiver))
                    .map_err(|error| Error::Storage(format!("State lock thread: {error}")))?;
                *locker = Some(requests);
            }
            let request = LockRequest { waiting, reply };
            if locker.as_ref().is_some_and(|l| l.send(request).is_err()) {
                // The thread is gone: start another for the next write.
                *locker = None;
                return Err(stopped());
            }
        }
        tokio::time::timeout_at(expiry, granted)
            .await
            .map_err(|_| busy())?
            .map_err(|_| stopped())?
    }
    fn checkout(&self) -> Result<Connection> {
        match self.idle.lock().pop() {
            Some(connection) => Ok(connection),
            None => open_connection(&self.path),
        }
    }
    /// A connection left mid-transaction is closed (rolling it back) rather
    /// than handed to the next caller.
    fn checkin(&self, connection: Connection) {
        if connection.is_autocommit() {
            let mut idle = self.idle.lock();
            if idle.len() < POOL_SIZE {
                idle.push(connection);
            }
        }
    }
    /// The init lock file, opened for this one use: a file shared by the
    /// handle's openers would be locked by whichever asked first, and then
    /// by the others too. Creates the state directory if need be.
    fn open_init_lock(path: &Path) -> Result<std::fs::File> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        crate::security::ensure_private_directory(parent)?;
        Ok(crate::auth::token_store::open_lock_file(
            &path.with_extension("init.lock"),
        )?)
    }
    /// Take the init lock using bounded non-blocking `try_lock` polling so a
    /// wedged `init.lock` never occupies `lock_thread` or stalls `write.lock`
    /// waiters. Dropping the future ends the wait immediately.
    async fn lock_init(&self) -> Result<HeldLock> {
        let path = self.path.clone();
        let file = Arc::new(
            tokio::task::spawn_blocking(move || Self::open_init_lock(&path))
                .await
                .map_err(|_| Error::Storage("State worker failed".into()))??,
        );
        let expiry = tokio::time::Instant::now() + INIT_LOCK_TIMEOUT;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(HeldLock {
                        file,
                        owner: None,
                        _turn: None,
                    });
                }
                Err(std::fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < expiry => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(std::fs::TryLockError::WouldBlock) => return Err(init_busy()),
                Err(std::fs::TryLockError::Error(error)) => return Err(Error::Io(error)),
            }
        }
    }
    /// Take the init lock on the calling thread, polling for it for at most
    /// `wait`: a synchronous caller has no future to drop and no deadline to
    /// follow.
    fn lock_init_blocking(&self, wait: Duration) -> Result<HeldLock> {
        let file = Arc::new(Self::open_init_lock(&self.path)?);
        let started = std::time::Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(HeldLock {
                        file,
                        owner: None,
                        _turn: None,
                    });
                }
                Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < wait => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::WouldBlock) => return Err(init_busy()),
                Err(std::fs::TryLockError::Error(error)) => return Err(Error::Io(error)),
            }
        }
    }
    /// Open the state file, building it first if it does not exist, and say
    /// whether it is current. Takes no lock: a new file is moved into place
    /// whole or not at all (see the module documentation). A current file
    /// must meet the store's invariants; one that is behind is checked once
    /// it is migrated ([`prepare`](Self::prepare)).
    fn open_unlocked(&self) -> Result<Opened> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        crate::security::ensure_private_directory(parent)?;
        if !self.path.exists() {
            self.create_new_file(parent)?;
        }
        crate::security::verify_file_permissions(&self.path)?;
        let connection = open_connection(&self.path)?;
        remove_stale_builds(&self.path, STALE_BUILD_AGE);
        Ok(if self.is_current(&connection) {
            crate::reconciliation::check_stored_order_ids(&connection)?;
            Opened::Ready(connection)
        } else {
            Opened::Behind(connection)
        })
    }
    /// Whether `connection`'s file is complete, in WAL mode and at the newest
    /// schema, with nothing left to import. Anything else, including a file
    /// that cannot be read, is for the locked path to judge: another opener
    /// of an older release may be part way through creating it.
    fn is_current(&self, connection: &Connection) -> bool {
        let current = || -> Result<bool> {
            if !table_exists(connection, "meta")?
                || schema_version(connection)? != Some(SCHEMA_VERSION)
                || !baseline_tables_present(connection)?
            {
                return Ok(false);
            }
            let mode: String = connection
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .map_err(sql)?;
            if !mode.eq_ignore_ascii_case("wal") {
                return Ok(false);
            }
            let imported = meta::exists(connection, "legacy_imported")?;
            Ok(imported || !self.legacy.as_deref().is_some_and(Path::exists))
        };
        current().unwrap_or(false)
    }
    /// Build a new state file and move it into place, unless another opener
    /// moves theirs first, in which case theirs stands and this one's copy is
    /// discarded.
    fn create_new_file(&self, parent: &Path) -> Result<()> {
        let mut name = self.path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
        let temp = self.path.with_file_name(name);
        let created = (|| {
            // As private as the state file, from the moment it exists.
            let file = reserve_backup_file(&temp)?;
            failpoint("reserved");
            build_database(&temp, self.legacy.as_deref())?;
            failpoint("built");
            // The one flush: everything in the file is on disk before it has
            // the state file's name.
            file.sync_all()?;
            failpoint("flushed");
            match crate::security::rename_noclobber(&temp, &self.path) {
                Ok(()) => {}
                // Lost the race: the winner's file is complete.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
                Err(error) => return Err(error.into()),
            }
            failpoint("moved");
            // The new name is on disk before any write to the file is.
            crate::security::sync_directory(parent)?;
            #[cfg(windows)]
            file.sync_all()?;
            failpoint("published");
            Ok(())
        })();
        discard_build(&temp);
        created
    }
    /// Prepare an existing file that is behind, under the init lock, which is
    /// released when this returns, so that two openers cannot race the
    /// migration.
    fn prepare(&self, mut connection: Connection, held: HeldLock) -> Result<Connection> {
        connection
            .execute_batch("PRAGMA journal_mode=WAL")
            .map_err(sql)?;
        validate_existing(&connection)?;
        migrate(&mut connection)?;
        if let Some(legacy) = self.legacy.as_deref().filter(|p| p.exists()) {
            import_legacy(&mut connection, legacy)?;
        }
        crate::reconciliation::check_stored_order_ids(&connection)?;
        drop(held);
        Ok(connection)
    }
}

/// Build a SQLite `file:` URI with `?immutable=1` for read-only backup inspection.
fn sqlite_immutable_uri(path: &Path) -> Result<String> {
    let abs = std::path::absolute(path)?;
    let mut url = url::Url::from_file_path(&abs).map_err(|()| {
        Error::InvalidParameter("Backup path cannot be represented as a URI".into())
    })?;
    url.set_query(Some("immutable=1"));
    Ok(url.into())
}

/// Open or privately create the sibling `quota.sqlite3` database configured
/// for low-latency cross-process quota accounting (`WAL` + `synchronous=NORMAL`).
fn open_quota_connection(path: &Path) -> Result<Connection> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    crate::security::ensure_private_directory(parent)?;
    if !path.exists() {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
        let temp = path.with_file_name(name);
        let created = (|| {
            let file = reserve_backup_file(&temp)?;
            {
                let conn = Connection::open(&temp).map_err(sql)?;
                conn.execute_batch(
                    "PRAGMA synchronous=OFF; PRAGMA journal_mode=MEMORY; \
                     CREATE TABLE IF NOT EXISTS quota(key TEXT NOT NULL, at INTEGER NOT NULL); \
                     CREATE INDEX IF NOT EXISTS quota_window ON quota(key,at); \
                     CREATE TABLE IF NOT EXISTS quota_config(key TEXT PRIMARY KEY, per_second INTEGER NOT NULL, burst INTEGER NOT NULL);",
                )
                .map_err(sql)?;
                let mode: String = conn
                    .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
                    .map_err(sql)?;
                if !mode.eq_ignore_ascii_case("wal") {
                    return Err(Error::Storage(
                        "Quota database would not switch to WAL mode".into(),
                    ));
                }
                conn.close().map_err(|(_, e)| sql(e))?;
            }
            file.sync_all()?;
            match crate::security::rename_noclobber(&temp, path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
                Err(error) => return Err(error.into()),
            }
            crate::security::sync_directory(parent)?;
            Ok::<_, Error>(())
        })();
        discard_build(&temp);
        created?;
    }
    crate::security::verify_file_permissions(path)?;
    let conn = Connection::open(path).map_err(sql)?;
    conn.busy_timeout(BUSY_TIMEOUT).map_err(sql)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA trusted_schema=OFF; \
         CREATE TABLE IF NOT EXISTS quota(key TEXT NOT NULL, at INTEGER NOT NULL); \
         CREATE INDEX IF NOT EXISTS quota_window ON quota(key,at); \
         CREATE TABLE IF NOT EXISTS quota_config(key TEXT PRIMARY KEY, per_second INTEGER NOT NULL, burst INTEGER NOT NULL);",
    )
    .map_err(sql)?;
    Ok(conn)
}

#[cfg(test)]
mod tests;
