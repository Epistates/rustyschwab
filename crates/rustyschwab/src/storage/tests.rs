use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn insert(c: &Connection, key: &str) -> Result<()> {
    c.execute(
        "INSERT INTO meta VALUES(?1,'') ON CONFLICT(key) DO NOTHING",
        [key],
    )
    .map(drop)
    .map_err(sql)
}

/// Hold SQLite's write lock for `hold`, then commit an insert of `key`.
fn hold_and_insert(c: &mut Connection, key: &str, hold: Duration) -> Result<()> {
    let tx = c
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(sql)?;
    std::thread::sleep(hold);
    insert(&tx, key)?;
    tx.commit().map_err(sql)
}

/// Two handles on one file, as two processes would have: one writes
/// back to back, and the other asks for a single write. It is served
/// within a turn or two. Polling for SQLite's lock, the busy writer was
/// almost always first back, so the other waited through many of its
/// commits and could give up after five seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_writer_on_another_handle_gets_a_turn_beside_a_steady_one() {
    let dir = tempfile::tempdir().unwrap();
    let busy = StateDatabase::new(dir.path().join("steady.json"));
    let other = StateDatabase::new(busy.path().to_owned());
    busy.run(|_| Ok(())).await.unwrap();
    other.run(|_| Ok(())).await.unwrap();
    let committed = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let steady = {
        let (busy, committed, done) = (busy.clone(), committed.clone(), done.clone());
        tokio::spawn(async move {
            // Longer than the timeout in all, should the other write
            // have to wait for this to stop.
            for n in 0..300 {
                if done.load(Ordering::Relaxed) {
                    break;
                }
                let committed = committed.clone();
                busy.write(move |c| {
                    hold_and_insert(c, &format!("steady{n}"), Duration::from_millis(25))?;
                    committed.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })
                .await
                .unwrap();
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let before = committed.load(Ordering::Relaxed);
    other.write(|c| insert(c, "other")).await.unwrap();
    let during = committed.load(Ordering::Relaxed) - before;
    done.store(true, Ordering::Relaxed);
    steady.await.unwrap();
    assert!(during <= 3, "{during} writes went ahead of a waiting one");
}

/// Writers on one handle are served in the order they asked: none gets
/// a second turn while another is waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writers_on_one_handle_take_turns_in_the_order_they_asked() {
    let dir = tempfile::tempdir().unwrap();
    let database = StateDatabase::new(dir.path().join("turns.json"));
    database.run(|_| Ok(())).await.unwrap();
    let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let tasks: Vec<_> = (0..4)
        .map(|task| {
            let (database, order) = (database.clone(), order.clone());
            tokio::spawn(async move {
                for n in 0..5 {
                    let order = order.clone();
                    database
                        .write(move |c| {
                            order.lock().push(task);
                            hold_and_insert(c, &format!("t{task}n{n}"), Duration::from_millis(25))
                        })
                        .await
                        .unwrap();
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    let order = order.lock();
    assert_eq!(order.len(), 20);
    assert!(order.windows(2).all(|w| w[0] != w[1]), "{order:?}");
}

/// A write whose turn does not come fails as busy and never runs; the turn it was waiting for passes to the next writer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_that_gets_no_turn_fails_as_busy_and_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let database = StateDatabase::new(dir.path().join("held.json"));
    database.run(|_| Ok(())).await.unwrap();
    let held = hold_write_lock(&database);
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    let refused = database
        .write_within(Duration::from_millis(200), move |c| {
            flag.store(true, Ordering::Relaxed);
            insert(c, "late")
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, Error::StateBusy(m) if m.contains("write turn")),
        "{refused:?}"
    );
    held.unlock().unwrap();
    database.write(|c| insert(c, "next")).await.unwrap();
    assert!(!ran.load(Ordering::Relaxed));
    let late: bool = database.run(|c| meta::exists(c, "late")).await.unwrap();
    assert!(!late);
}

/// Another process in the middle of a write: the write lock file,
/// locked from a handle of its own.
fn hold_write_lock(database: &StateDatabase) -> std::fs::File {
    let held =
        crate::auth::token_store::open_lock_file(&database.path().with_extension("write.lock"))
            .unwrap();
    held.lock().unwrap();
    held
}

/// A caller that stops waiting (its own deadline, a cancelled task) takes
/// its write with it: when the lock comes free, the write is not run for
/// a caller that has gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_whose_caller_went_away_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let database = StateDatabase::new(dir.path().join("gone.json"));
    database.run(|_| Ok(())).await.unwrap();
    let held = hold_write_lock(&database);
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    // The caller's deadline is shorter than the write's own wait.
    let waited = tokio::time::timeout(
        Duration::from_millis(200),
        database.write(move |c| {
            flag.store(true, Ordering::Relaxed);
            insert(c, "gone")
        }),
    )
    .await;
    assert!(waited.is_err(), "the lock was held: {waited:?}");
    // And a task that is aborted rather than timed out.
    let flag = ran.clone();
    let handle = database.clone();
    let task = tokio::spawn(async move {
        handle
            .write(move |c| {
                flag.store(true, Ordering::Relaxed);
                insert(c, "aborted")
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    task.abort();
    let _ = task.await;
    held.unlock().unwrap();
    // Requests are served in order, so once this write is done, both
    // earlier ones have been given up on.
    database.write(|c| insert(c, "next")).await.unwrap();
    assert!(!ran.load(Ordering::Relaxed));
    for key in ["gone", "aborted"] {
        let present = database.run(move |c| meta::exists(c, key)).await.unwrap();
        assert!(!present, "{key}");
    }
}

/// A writer waiting for a lock that another process keeps does not hold
/// up the end of the runtime it waits in: the wait is on a thread of its
/// own, not on the runtime's blocking pool.
#[test]
fn a_runtime_shuts_down_while_a_writer_waits_for_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let database = StateDatabase::new(dir.path().join("shutdown.json"));
    let (done, finished) = std::sync::mpsc::channel();
    let runner = {
        let database = database.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(database.run(|_| Ok(()))).unwrap();
            let held = hold_write_lock(&database);
            runtime.spawn({
                let database = database.clone();
                async move { database.write(|c| insert(c, "waiting")).await }
            });
            // Long enough for the writer to be waiting in the operating
            // system's queue for the lock.
            std::thread::sleep(Duration::from_millis(300));
            drop(runtime);
            done.send(()).unwrap();
            held.unlock().unwrap();
        })
    };
    finished
        .recv_timeout(Duration::from_secs(3))
        .expect("dropping the runtime waited for the writer");
    runner.join().unwrap();
}

/// A write that finds the lock free is not cut short by a paused clock:
/// tests that pause Tokio's time (`start_paused`) run the SDK's writes
/// as they do any other blocking work, and the five seconds a write may
/// wait for its turn do not pass while it runs.
#[tokio::test(start_paused = true)]
async fn a_write_completes_under_a_paused_clock() {
    let dir = tempfile::tempdir().unwrap();
    let database = StateDatabase::new(dir.path().join("paused.json"));
    for n in 0..5 {
        database
            .write(move |c| {
                std::thread::sleep(Duration::from_millis(50));
                insert(c, &format!("paused{n}"))
            })
            .await
            .unwrap();
    }
}

/// A handle on a state file that an earlier release left one migration
/// behind, so that opening it must take the init lock.
fn one_release_behind(dir: &Path, name: &str) -> StateDatabase {
    let first = StateDatabase::new(dir.join(name));
    first.open().unwrap();
    Connection::open(first.path())
        .unwrap()
        .execute_batch(&format!(
            "DELETE FROM schema_migrations WHERE version={SCHEMA_VERSION};
                 UPDATE meta SET value='{}' WHERE key='schema'",
            SCHEMA_VERSION - 1
        ))
        .unwrap();
    StateDatabase::new(first.path().to_owned())
}

/// Another opener in the middle of preparing the file: the init lock,
/// locked from a handle of its own.
fn hold_init_lock(database: &StateDatabase) -> std::fs::File {
    let held = Inner::open_init_lock(database.path()).unwrap();
    held.lock().unwrap();
    held
}

/// Unlock `held` after `delay`, from a thread of its own.
fn release_after(held: std::fs::File, delay: Duration) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        held.unlock().unwrap();
    })
}

/// Once the init lock is free again, nothing holds it: the request of a
/// caller that went away was granted the lock, found nobody waiting and
/// gave it back, so another can take it, and the handle's lock thread is
/// free for the next request.
async fn assert_lock_given_back(database: &StateDatabase) {
    let probe = Inner::open_init_lock(database.path()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match probe.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => panic!("the lock was never given back: {error:?}"),
        }
    }
    probe.unlock().unwrap();
    database.write(|c| insert(c, "next")).await.unwrap();
}

/// An async caller sets its own deadline by dropping the future (here,
/// `tokio::time::timeout`): while another opener keeps the file, the call
/// ends at that deadline and not at the five seconds of the wait itself,
/// the write never runs, and no lock or waiting thread is left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_deadline_ends_the_wait_for_a_busy_opener() {
    let dir = tempfile::tempdir().unwrap();
    let database = one_release_behind(dir.path(), "deadline.json");
    let held = hold_init_lock(&database);
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    let started = std::time::Instant::now();
    let waited = tokio::time::timeout(
        Duration::from_millis(300),
        database.write(move |c| {
            flag.store(true, Ordering::Relaxed);
            insert(c, "early")
        }),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(waited.is_err(), "the lock was held: {waited:?}");
    assert!(elapsed >= Duration::from_millis(290), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    held.unlock().unwrap();
    assert_lock_given_back(&database).await;
    assert!(!ran.load(Ordering::Relaxed));
    assert!(!database.run(|c| meta::exists(c, "early")).await.unwrap());
}

/// A write waits for a busy opener and goes ahead once it lets go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_waits_for_a_busy_opener_that_lets_go() {
    let dir = tempfile::tempdir().unwrap();
    let database = one_release_behind(dir.path(), "patient.json");
    let released = release_after(hold_init_lock(&database), Duration::from_millis(300));
    let started = std::time::Instant::now();
    // A caller's deadline that outlasts the other opener.
    tokio::time::timeout(
        Duration::from_secs(30),
        database.write(|c| insert(c, "patient")),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(290));
    released.join().unwrap();
    assert!(database.run(|c| meta::exists(c, "patient")).await.unwrap());
}

/// A repair is one of the openers that take turns at the init lock:
/// while another holds it, the repair waits and does not run, and once
/// it lets go, the repair goes ahead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_waits_for_a_busy_opener_that_lets_go() {
    let dir = tempfile::tempdir().unwrap();
    let database = StateDatabase::new(dir.path().join("repair.json"));
    database.open().unwrap();
    let held = hold_init_lock(&database);
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    let waited = tokio::time::timeout(
        Duration::from_millis(300),
        database.repairing(move |c| {
            flag.store(true, Ordering::Relaxed);
            insert(c, "early")
        }),
    )
    .await;
    assert!(waited.is_err(), "the lock was held: {waited:?}");
    held.unlock().unwrap();
    assert_lock_given_back(&database).await;
    assert!(!ran.load(Ordering::Relaxed));
    database.repairing(|c| insert(c, "repaired")).await.unwrap();
    assert!(database.run(|c| meta::exists(c, "repaired")).await.unwrap());
    assert!(!database.run(|c| meta::exists(c, "early")).await.unwrap());
}

/// The turn to write has its own wait, counted from when the file is
/// open: a write that had to wait for another opener still gets all of
/// it. Here opening takes 1 s of a 2 s wait and the turn comes at 2.5 s,
/// which is after the wait would have run out had it started with the
/// call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_opening_does_not_shorten_the_wait_for_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let database = one_release_behind(dir.path(), "slow.json");
    let opener = release_after(hold_init_lock(&database), Duration::from_secs(1));
    let writer = release_after(hold_write_lock(&database), Duration::from_millis(2500));
    let started = std::time::Instant::now();
    database
        .write_within(Duration::from_secs(2), |c| insert(c, "slow"))
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(2400));
    opener.join().unwrap();
    writer.join().unwrap();
    assert!(database.run(|c| meta::exists(c, "slow")).await.unwrap());
}

/// Openers on one handle that wait for the init lock each follow their own
/// caller: one that stops waiting does not hold up the one in front.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openers_on_one_handle_each_end_their_wait_with_their_caller() {
    let dir = tempfile::tempdir().unwrap();
    let database = one_release_behind(dir.path(), "queue.json");
    let held = hold_init_lock(&database);
    let patient = {
        let database = database.clone();
        tokio::spawn(async move { database.write(|c| insert(c, "patient")).await })
    };
    // The patient opener is waiting for the lock by now; the impatient
    // one is behind it.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    let waited = tokio::time::timeout(
        Duration::from_millis(300),
        database.write(|c| insert(c, "impatient")),
    )
    .await;
    assert!(waited.is_err(), "{waited:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
    held.unlock().unwrap();
    patient.await.unwrap().unwrap();
    assert!(
        !database
            .run(|c| meta::exists(c, "impatient"))
            .await
            .unwrap()
    );
}

/// The constructor has no future's deadline to follow, so it keeps a
/// bound of its own: `open_within` takes it as an argument.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_constructor_waits_for_another_opener_within_its_bound() {
    let dir = tempfile::tempdir().unwrap();
    let database = one_release_behind(dir.path(), "constructor.json");
    let held = hold_init_lock(&database);
    let started = std::time::Instant::now();
    let refused = database
        .open_within(Duration::from_millis(300))
        .unwrap_err();
    assert!(
        matches!(&refused, Error::StateBusy(m) if m.contains("initialization")),
        "{refused:?}"
    );
    assert!(started.elapsed() >= Duration::from_millis(290));
    assert!(started.elapsed() < Duration::from_secs(3));
    held.unlock().unwrap();
    let released = release_after(hold_init_lock(&database), Duration::from_millis(300));
    database.open_within(Duration::from_secs(20)).unwrap();
    released.join().unwrap();
}

/// The bounds that `open` and `run` have, with no deadline of their own,
/// are the five seconds the opener has always had: no wait gets longer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_and_run_give_up_on_a_busy_opener_after_five_seconds() {
    assert_eq!(INIT_LOCK_TIMEOUT, Duration::from_secs(5));
    let dir = tempfile::tempdir().unwrap();
    let database = one_release_behind(dir.path(), "bound.json");
    let held = hold_init_lock(&database);
    let constructor = {
        let database = database.clone();
        tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            (database.open(), started.elapsed())
        })
    };
    let started = std::time::Instant::now();
    let refused = database.run(|_| Ok(())).await.unwrap_err();
    let waited = started.elapsed();
    assert!(matches!(refused, Error::StateBusy(_)), "{refused:?}");
    assert!(waited >= Duration::from_millis(4900), "{waited:?}");
    assert!(waited < Duration::from_secs(8), "{waited:?}");
    let (opened, waited) = constructor.await.unwrap();
    assert!(matches!(opened, Err(Error::StateBusy(_))), "{opened:?}");
    assert!(waited >= Duration::from_millis(4900), "{waited:?}");
    assert!(waited < Duration::from_secs(8), "{waited:?}");
    held.unlock().unwrap();
}

/// A caller that stops waiting for the file takes its request with it: no
/// thread keeps waiting for the lock once it is free, and nothing holds
/// it afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_opener_whose_caller_went_away_leaves_no_lock_held() {
    let dir = tempfile::tempdir().unwrap();
    let database = one_release_behind(dir.path(), "abandoned.json");
    let held = hold_init_lock(&database);
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    // Dropped by its own timeout.
    let waited = tokio::time::timeout(
        Duration::from_millis(200),
        database.write(move |c| {
            flag.store(true, Ordering::Relaxed);
            insert(c, "timed-out")
        }),
    )
    .await;
    assert!(waited.is_err(), "the lock was held: {waited:?}");
    // Aborted.
    let flag = ran.clone();
    let handle = database.clone();
    let task = tokio::spawn(async move {
        handle
            .write(move |c| {
                flag.store(true, Ordering::Relaxed);
                insert(c, "aborted")
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    task.abort();
    let _ = task.await;
    held.unlock().unwrap();
    assert_lock_given_back(&database).await;
    assert!(!ran.load(Ordering::Relaxed));
    for key in ["timed-out", "aborted"] {
        let present = database.run(move |c| meta::exists(c, key)).await.unwrap();
        assert!(!present, "{key}");
    }
}

/// `path` is a complete state file, closed: in WAL mode by its header,
/// intact, at the newest schema, with every baseline table.
fn assert_complete(path: &Path) {
    let header = std::fs::read(path).unwrap();
    assert_eq!(header[18..20], [2, 2], "not in WAL mode: {path:?}");
    let connection = Connection::open(path).unwrap();
    integrity_check(&connection).unwrap();
    assert_eq!(schema_version(&connection).unwrap(), Some(SCHEMA_VERSION));
    assert!(baseline_tables_present(&connection).unwrap());
    let applied: i64 = connection
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(applied, MIGRATIONS.len() as i64);
}

/// Files in `dir` that a build leaves, or SQLite leaves beside the state
/// file or a build.
fn leftovers(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp") || n.ends_with("-journal"))
        .collect()
}

/// Every flush to disk costs, and on a slow disk a new file's migrations
/// took seconds: the file is built whole, in one transaction, in a private
/// file, and moved into place with one flush. It is closed, with no log
/// beside it, and its first opener finds it ready and writes nothing.
#[tokio::test]
async fn a_new_state_file_is_built_whole_and_opens_without_a_write() {
    let dir = tempfile::tempdir().unwrap();
    let database = StateDatabase::new(dir.path().join("fresh.json"));
    let state = database.path().to_owned();
    let parent = state.parent().unwrap();
    crate::security::ensure_private_directory(parent).unwrap();
    database.inner.create_new_file(parent).unwrap();
    assert_complete(&state);
    crate::security::verify_file_permissions(&state).unwrap();
    let mut names: Vec<_> = std::fs::read_dir(parent)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["state.sqlite3"]);
    // Opening it needs no init lock and changes nothing in the file.
    let held = hold_init_lock(&database);
    let before = std::fs::read(&state).unwrap();
    database.run(|_| Ok(())).await.unwrap();
    assert_eq!(std::fs::read(&state).unwrap(), before);
    let log = std::fs::metadata(state.with_extension("sqlite3-wal"));
    assert!(log.is_ok_and(|log| log.len() == 0) || !state.with_extension("sqlite3-wal").exists());
    held.unlock().unwrap();
}

/// A new file is created whole, or not at all: the opener that loses the
/// race leaves the winner's file as it was and removes its own.
#[test]
fn an_opener_that_loses_the_race_to_create_leaves_the_winners_file() {
    let dir = tempfile::tempdir().unwrap();
    let database = StateDatabase::new(dir.path().join("race.json"));
    let state = database.path().to_owned();
    let parent = state.parent().unwrap();
    crate::security::ensure_private_directory(parent).unwrap();
    database.inner.create_new_file(parent).unwrap();
    let before = std::fs::read(&state).unwrap();
    database.inner.create_new_file(parent).unwrap();
    assert_eq!(std::fs::read(&state).unwrap(), before);
    assert!(leftovers(parent).is_empty(), "{:?}", leftovers(parent));
}

/// Openers that create one file at the same moment, in separate handles
/// as separate processes would have, all end with the one complete file.
#[test]
fn openers_racing_to_create_a_state_file_share_one_complete_file() {
    for round in 0..10 {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state").join("state.sqlite3");
        let start = Arc::new(std::sync::Barrier::new(8));
        let openers: Vec<_> = (0..8)
            .map(|_| {
                let (state, start) = (state.clone(), start.clone());
                std::thread::spawn(move || {
                    let database = StateDatabase::new(state);
                    start.wait();
                    database.open().map(|()| database)
                })
            })
            .collect();
        let databases: Vec<_> = openers
            .into_iter()
            .map(|o| {
                o.join()
                    .unwrap()
                    .unwrap_or_else(|e| panic!("round {round}: {e}"))
            })
            .collect();
        drop(databases);
        assert_complete(&state);
        let parent = state.parent().unwrap();
        assert!(leftovers(parent).is_empty(), "{:?}", leftovers(parent));
    }
}

/// A new file is not prepared under the init lock, and neither is a
/// current one: another opener holding it does not keep them waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_file_that_is_behind_waits_for_the_init_lock() {
    let dir = tempfile::tempdir().unwrap();
    let new = StateDatabase::new(dir.path().join("new.json"));
    let held = hold_init_lock(&new);
    new.write_within(Duration::from_millis(500), |c| insert(c, "a"))
        .await
        .unwrap();
    held.unlock().unwrap();
    let current = StateDatabase::new(new.path().to_owned());
    let held = hold_init_lock(&current);
    current
        .write_within(Duration::from_millis(500), |c| insert(c, "b"))
        .await
        .unwrap();
    held.unlock().unwrap();
    let behind = one_release_behind(dir.path(), "behind.json");
    let held = hold_init_lock(&behind);
    let waited =
        tokio::time::timeout(Duration::from_millis(300), behind.write(|c| insert(c, "c"))).await;
    assert!(waited.is_err(), "{waited:?}");
    held.unlock().unwrap();
}

/// The temporary files a crashed build leaves are removed once they are
/// old enough to have no owner, together with SQLite's files beside them,
/// and nothing else is.
#[test]
fn stale_builds_are_removed_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state.sqlite3");
    let id = uuid::Uuid::new_v4().simple().to_string();
    let build = format!("state.sqlite3.{id}.tmp");
    let ours = [
        build.clone(),
        format!("{build}-wal"),
        format!("{build}-shm"),
        format!("{build}-journal"),
    ];
    let theirs = [
        "state.sqlite3".to_owned(),
        "state.sqlite3-wal".to_owned(),
        "state.sqlite3-shm".to_owned(),
        "state.write.lock".to_owned(),
        "state.init.lock".to_owned(),
        "state.sqlite3.backup".to_owned(),
        format!("other.sqlite3.{id}.tmp"),
        "state.sqlite3.notahexid.tmp".to_owned(),
    ];
    for name in ours.iter().chain(&theirs) {
        std::fs::write(dir.path().join(name), b"x").unwrap();
    }
    // Too young to be anybody's stray: a build may be running.
    remove_stale_builds(&state, STALE_BUILD_AGE);
    assert!(ours.iter().all(|n| dir.path().join(n).exists()));
    remove_stale_builds(&state, Duration::ZERO);
    assert!(ours.iter().all(|n| !dir.path().join(n).exists()));
    assert!(theirs.iter().all(|n| dir.path().join(n).exists()));
}

/// A child process for the crash tests: it opens a new state file in the
/// directory it is given, and the parent stops it. It does nothing when
/// run as one of the unit tests.
#[test]
fn crash_test_child() {
    if let Some(dir) = std::env::var_os("RUSTYSCHWAB_TEST_CRASH_DIR") {
        StateDatabase::new(PathBuf::from(dir).join("state.sqlite3"))
            .open()
            .unwrap();
    }
}

fn child(dir: &Path) -> std::process::Command {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "storage::tests::crash_test_child",
            "--test-threads=1",
        ])
        .env("RUSTYSCHWAB_TEST_CRASH_DIR", dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    child
}

/// What a state location holds after a crash: no state file, or a
/// complete one, and a later opener gets a working file either way.
fn assert_recovers(dir: &Path) {
    let state = dir.join("state.sqlite3");
    if state.exists() {
        assert_complete(&state);
    }
    let database = StateDatabase::new(state.clone());
    database.open().unwrap();
    assert_complete(&state);
    remove_stale_builds(&state, Duration::ZERO);
    assert!(leftovers(dir).is_empty(), "{:?}", leftovers(dir));
}

/// A process that dies while it builds the state file leaves no state
/// file: only the temporary one, which the next opener removes once it is
/// old. One that dies after the move leaves the complete file.
#[test]
fn a_crash_before_the_move_leaves_no_state_file() {
    for point in ["reserved", "built", "flushed"] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let status = child(&dir)
            .env("RUSTYSCHWAB_TEST_CRASH_AT", point)
            .status()
            .unwrap();
        assert!(!status.success(), "{point}: the child did not crash");
        assert!(!dir.join("state.sqlite3").exists(), "{point}");
        assert_eq!(leftovers(&dir).len(), 1, "{point}");
        assert_recovers(&dir);
    }
}

#[test]
fn a_crash_after_the_move_leaves_the_complete_file() {
    for point in ["moved", "published"] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let status = child(&dir)
            .env("RUSTYSCHWAB_TEST_CRASH_AT", point)
            .status()
            .unwrap();
        assert!(!status.success(), "{point}: the child did not crash");
        assert!(leftovers(&dir).is_empty(), "{point}");
        assert_complete(&dir.join("state.sqlite3"));
        assert_recovers(&dir);
    }
}

/// Killed at any instant, not only the ones named: the same holds.
#[test]
fn a_process_killed_at_any_instant_leaves_no_file_or_a_complete_one() {
    for delay in (0..160).step_by(5) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let mut child = child(&dir).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(delay));
        let _ = child.kill();
        let _ = child.wait();
        assert_recovers(&dir);
    }
}

#[tokio::test]
async fn open_connection_sets_hardening_pragmas() {
    let dir = tempfile::tempdir().unwrap();
    let db = StateDatabase::new(dir.path().join("state.json"));
    let (trusted_schema, secure_delete): (i64, i64) = db
        .run(|c| {
            let trusted: i64 = c
                .query_row("PRAGMA trusted_schema", [], |r| r.get(0))
                .map_err(sql)?;
            let secure: i64 = c
                .query_row("PRAGMA secure_delete", [], |r| r.get(0))
                .map_err(sql)?;
            Ok((trusted, secure))
        })
        .await
        .unwrap();
    assert_eq!(trusted_schema, 0);
    assert_eq!(secure_delete, 1);
}

#[tokio::test]
async fn backup_and_restore_are_atomic_and_leave_no_tmp_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = StateDatabase::new(dir.path().join("src/state.json"));
    db.write(|c| insert(c, "marker")).await.unwrap();
    let backup_dir = dir.path().join("backups");
    let backup_path = backup_dir.join("state.sqlite3");
    db.backup(backup_path.clone()).await.unwrap();
    assert!(backup_path.exists());
    let leftovers: Vec<_> = std::fs::read_dir(&backup_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Restoring to a fresh path succeeds and leaves no .tmp files.
    let restore_path = dir.path().join("restored/state.sqlite3");
    let restored = StateDatabase::restore(backup_path.clone(), restore_path.clone())
        .await
        .unwrap();
    assert!(restored.run(|c| meta::exists(c, "marker")).await.unwrap());
    let restore_leftovers: Vec<_> = std::fs::read_dir(restore_path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(restore_leftovers.is_empty(), "{restore_leftovers:?}");

    // Restoring a backup with a non-canonical order ID at current schema fails cleanly.
    let bad_backup = backup_dir.join("bad.sqlite3");
    std::fs::copy(&backup_path, &bad_backup).unwrap();
    {
        let conn = Connection::open(&bad_backup).unwrap();
        conn.execute(
            "INSERT INTO orders VALUES('A','007',0,'{\"orderId\":\"007\",\"status\":\"WORKING\"}')",
            [],
        )
        .unwrap();
    }
    let bad_target = dir.path().join("bad-restored/state.sqlite3");
    assert!(
        StateDatabase::restore(bad_backup, bad_target.clone())
            .await
            .is_err()
    );
    assert!(!bad_target.exists());
    if let Some(parent) = bad_target.parent().filter(|p| p.exists()) {
        let bad_leftovers: Vec<_> = std::fs::read_dir(parent)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(bad_leftovers.is_empty(), "{bad_leftovers:?}");
    }
}

#[test]
fn import_legacy_ignores_duplicate_order_tags() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("legacy.json");
    let records = serde_json::json!({
        "a1": {
            "attempt_id": "a1",
            "account": "A",
            "operation": "place_order",
            "request": {"tag": "dup-tag"},
            "created_at": 1,
            "outcome": {"status": "rejected"},
            "dedup_key": null,
            "armed": false
        },
        "a2": {
            "attempt_id": "a2",
            "account": "A",
            "operation": "place_order",
            "request": {"tag": "dup-tag"},
            "created_at": 2,
            "outcome": {"status": "rejected"},
            "dedup_key": null,
            "armed": false
        }
    });
    crate::security::secure_file_write(&legacy, records.to_string().as_bytes()).unwrap();
    let db_path = dir.path().join("state.sqlite3");
    let mut conn = Connection::open(&db_path).unwrap();
    migrate(&mut conn).unwrap();
    import_legacy(&mut conn, &legacy).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM used_order_tags WHERE account='A' AND tag='dup-tag'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn quota_db_is_decoupled_from_state_write_lock() {
    use crate::coordination::Coordinator;
    let dir = tempfile::tempdir().unwrap();
    let db = StateDatabase::new(dir.path().join("decoupled.json"));
    db.open().unwrap();
    let quota_path = db.quota_db_path();
    assert_eq!(
        quota_path,
        db.path().parent().unwrap().join("quota.sqlite3")
    );
    // First call records `(10, 10)` in `quota.sqlite3` without touching `state.write.lock`.
    let held = hold_write_lock(&db);
    tokio::time::timeout(Duration::from_secs(2), db.quota("cred", 10, 10))
        .await
        .expect("quota must not wait on state.write.lock")
        .unwrap()
        .is_zero()
        .then_some(())
        .expect("first quota admitted immediately");
    tokio::time::timeout(Duration::from_secs(2), db.quota("cred", 10, 10))
        .await
        .expect("steady-state quota must not wait on state.write.lock")
        .unwrap();
    held.unlock().unwrap();
    let conn = Connection::open(&quota_path).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert!(mode.eq_ignore_ascii_case("wal"));
}

#[test]
fn single_component_relative_sqlite3_path_uses_dot_parent() {
    let db = StateDatabase::new(PathBuf::from("state.sqlite3"));
    assert_eq!(db.quota_db_path(), Path::new(".").join("quota.sqlite3"));
}

#[tokio::test]
async fn backup_switches_to_delete_journal_mode_and_restore_uses_immutable_uri() {
    let dir = tempfile::tempdir().unwrap();
    let db = StateDatabase::new(dir.path().join("src/state.json"));
    db.write(|c| insert(c, "marker")).await.unwrap();
    let backup = dir.path().join("backups/state.sqlite3");
    db.backup(backup.clone()).await.unwrap();
    let header = std::fs::read(&backup).unwrap();
    assert_eq!(
        header[18..20],
        [1, 1],
        "backup must use DELETE journal mode, not WAL"
    );
    assert!(!sidecar(&backup, "-wal").exists());
    assert!(!sidecar(&backup, "-shm").exists());
    let restored = StateDatabase::restore(backup, dir.path().join("restored/state.sqlite3"))
        .await
        .unwrap();
    assert!(restored.run(|c| meta::exists(c, "marker")).await.unwrap());
}

#[cfg(unix)]
#[test]
fn import_legacy_rejects_insecure_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("legacy.json");
    std::fs::write(&legacy, b"{}").unwrap();
    std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut conn = Connection::open(dir.path().join("state.sqlite3")).unwrap();
    migrate(&mut conn).unwrap();
    assert!(import_legacy(&mut conn, &legacy).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wedged_init_lock_does_not_stall_write_lock_waiters() {
    let dir = tempfile::tempdir().unwrap();
    let behind = one_release_behind(dir.path(), "isolated.json");
    let held_init = hold_init_lock(&behind);
    let waiter = {
        let behind = behind.clone();
        tokio::spawn(async move { behind.run(|_| Ok(())).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Meanwhile, a second handle on the same file opens write.lock without stalling.
    let sibling = StateDatabase::new(dir.path().join("other/state.sqlite3"));
    sibling.write(|c| insert(c, "ok")).await.unwrap();
    // And behind's own lock_thread is never occupied by init.lock.
    assert!(behind.inner.locker.lock().is_none());
    waiter.abort();
    held_init.unlock().unwrap();
}
