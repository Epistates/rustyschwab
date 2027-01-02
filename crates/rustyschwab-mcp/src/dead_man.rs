//! A principal's dead-man switch: when it has made no tool call for its
//! window, the server cancels the working orders it placed.
//!
//! An agent that crashes, hangs or loses its connection leaves its orders
//! working with nobody watching them. `dead_man_secs` is the operator's own
//! safety control for that case, so it is not one of the principal's tools
//! and does not wait on `SCHWAB_MCP_ALLOW_CANCEL`: the cancels go straight
//! to the backend, which the SDK exempts from the circuit breaker.
//!
//! - **Liveness.** Every tool call by the principal, of any kind, resets
//!   its timer. While a call is in flight the principal is not silent, so a
//!   submission held for an operator's approval cannot expire it.
//! - **One watcher per principal.** A [`Beacon`] is shared by every clone
//!   of the principal's [`AuthorizedServer`](crate::policy::AuthorizedServer),
//!   whatever the sessions or transport, and one task watches it. The task
//!   ends when the last clone is dropped. A [`Liveness`] registry, shared
//!   by the servers a policy reload rebuilds, retires the previous
//!   generation's beacon as it arms the next, which inherits the timer, so a
//!   reload neither doubles the watcher nor grants a fresh window.
//! - **Across processes.** Calls also touch the principal's heartbeat file
//!   ([`heartbeat_path`]), and a watcher whose window ran out waits out any
//!   call another process heard since. A stdio server whose client has gone
//!   stays for the switch ([`Beacon::outlive_client`]).
//! - **Once per silence.** After it fires the switch stays quiet until the
//!   principal's next call. A pass that fails (the venue could not be read,
//!   a cancel was refused) is retried a few times within the same silence.
//! - **Attribution.** Only orders this principal placed are cancelled,
//!   found from its audit records over the last 59 days: the venue
//!   order id a completed dispatch recorded, or, for a dispatch that
//!   recorded none (a lost acknowledgement, a process that died
//!   mid-dispatch), the order tag in the arguments it dispatched. Those are
//!   matched against the working orders the venue lists on the accounts the
//!   principal traded. Another principal's order on the same account is
//!   never touched.
//!
//! Each firing that found something working is recorded in the principal's
//! audit journal as a `dead_man_cancel` event with every order id and
//! outcome, logged at warn, and counted in
//! [`DEAD_MAN_FIRINGS_TOTAL`](crate::metrics::DEAD_MAN_FIRINGS_TOTAL).

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use rustyschwab::execution::{OrderJournal, SubmissionOutcome, SubmissionRecord};
use rustyschwab_types::trading::{Order, OrderStatus, OrdersParams};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::backend::Backend;
use crate::contract::ToolFailure;
use crate::journal::Dispatch;
use crate::policy::PrincipalPolicy;
use crate::portfolio::ORDER_LOOKBACK_DAYS;

/// The shortest window `dead_man_secs` may set. Shorter than an agent takes
/// to think between calls, the switch would cancel orders of a principal
/// that is working normally.
pub const MIN_WINDOW_SECS: u32 = 30;

/// The longest window `dead_man_secs` may set: a day, the life of a DAY
/// order. A longer silence is not one the switch is for.
pub const MAX_WINDOW_SECS: u32 = 86_400;

/// Initial delay before retrying a failed dead-man cancel pass.
const RETRY_AFTER: Duration = Duration::from_secs(10);

/// Cap on exponential backoff between dead-man cancel retries.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);

/// The kind of audit event a firing records.
pub const EVENT_KIND: &str = "dead_man_cancel";

/// What a principal's `get_server_status` says of its switch, so an agent
/// knows to keep calling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeadManStatus {
    /// Seconds of silence after which the principal's working orders are
    /// cancelled.
    pub window_secs: u64,
    /// Seconds until then if the principal makes no further call. The status
    /// call is itself a call and resets the timer, so this reads the whole
    /// window; it falls only between calls.
    pub seconds_left: u64,
}

/// What the watcher observes: when the principal last acted and how many of
/// its calls are running. Shared across policy reloads so an in-flight call
/// started before a reload keeps guarding against premature firing.
#[derive(Debug, Clone, Copy)]
struct Pulse {
    at: Instant,
    in_flight: u32,
}

#[derive(Debug)]
struct SharedPulse {
    pulse: watch::Sender<Pulse>,
}

/// A principal's liveness, shared by every clone of its server.
#[derive(Debug)]
pub struct Beacon {
    window: Duration,
    reaper: Reaper,
    shared: Arc<SharedPulse>,
    retired: watch::Sender<bool>,
    /// The principal's heartbeat file, shared with the other processes that
    /// serve it; see [`heartbeat_path`].
    heartbeat: std::path::PathBuf,
    /// When this process last touched `heartbeat`.
    touched: Mutex<Option<std::time::Instant>>,
    /// Coalesces overlapping heartbeat writes onto the blocking pool.
    touch_in_flight: Arc<AtomicBool>,
    /// Counts the watcher's firings, so a server whose client has gone can
    /// wait for the next one ([`Beacon::outlive_client`]).
    firings: watch::Receiver<u64>,
    /// True after `watch_silence` finishes firing until the principal's next
    /// call, so stdio shutdown exits immediately if it already fired.
    fired_since_last_pulse: Arc<AtomicBool>,
}

impl Beacon {
    /// Note that the principal is calling a tool, until the guard drops;
    /// the principal's clock restarts then.
    pub fn call(self: &Arc<Self>) -> Call {
        self.fired_since_last_pulse.store(false, Ordering::Release);
        self.shared.pulse.send_modify(|pulse| {
            pulse.at = Instant::now();
            pulse.in_flight += 1;
        });
        self.touch();
        Call(self.clone())
    }

    /// Tell the other processes serving the principal that it is alive, at
    /// most once a second (or a tenth of the window, if less).
    fn touch_every(&self) -> Duration {
        HEARTBEAT_EVERY.min(self.window / 10)
    }

    fn touch(&self) {
        {
            let mut touched = self.touched.lock();
            if touched.is_some_and(|at| at.elapsed() < self.touch_every()) {
                return;
            }
            *touched = Some(std::time::Instant::now());
        }
        if self
            .touch_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let path = self.heartbeat.clone();
        let flag = self.touch_in_flight.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                struct Clear(Arc<AtomicBool>);
                impl Drop for Clear {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _clear = Clear(flag);
                if let Err(e) = touch(&path) {
                    tracing::debug!(error = %e, "the dead-man heartbeat was not written");
                }
            });
        } else {
            struct Clear(Arc<AtomicBool>);
            impl Drop for Clear {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _clear = Clear(flag);
            if let Err(e) = touch(&path) {
                tracing::debug!(error = %e, "the dead-man heartbeat was not written");
            }
        }
    }

    /// Keep the switch after the client has gone (a stdio client that
    /// disconnected, or crashed), until it fires, or until another process
    /// shows the principal is back and takes over its watch. The silence
    /// that began with the principal's last call runs out as it would have
    /// with the client connected.
    pub async fn outlive_client(&self) {
        let left = self.status().seconds_left;
        let gone = std::time::SystemTime::now();
        let mut firings = self.firings.clone();
        firings.borrow_and_update();
        if self.fired_since_last_pulse.load(Ordering::Acquire) {
            tracing::info!("the dead-man switch already fired; exiting");
            return;
        }
        tracing::info!(
            seconds_left = left,
            "the client disconnected; the dead-man switch keeps the server until it fires"
        );
        // Later than this process's own last touch could be.
        let margin = self.touch_every() * 2;
        loop {
            tokio::select! {
                _ = firings.changed() => return,
                () = tokio::time::sleep(self.touch_every() * 5) => {
                    let path = self.heartbeat.clone();
                    let last = tokio::task::spawn_blocking(move || heard_at(&path))
                        .await
                        .ok()
                        .flatten();
                    if last.is_some_and(|at| at > gone + margin) {
                        tracing::info!(
                            "the principal is back through another server; its switch is that \
                             server's now"
                        );
                        return;
                    }
                }
            }
        }
    }

    /// The window and what is left of it.
    pub fn status(&self) -> DeadManStatus {
        let pulse = *self.shared.pulse.borrow();
        DeadManStatus {
            window_secs: self.window.as_secs(),
            seconds_left: self
                .window
                .saturating_sub(pulse.at.elapsed())
                .as_secs_f64()
                .ceil() as u64,
        }
    }

    /// Stop this beacon's watcher: a newer one has taken over.
    pub(crate) fn retire(&self) {
        let _ = self.retired.send(true);
    }

    pub(crate) fn was_retired(&self) -> bool {
        *self.retired.borrow()
    }

    pub(crate) fn reaper(&self) -> &Reaper {
        &self.reaper
    }

    pub(crate) fn window(&self) -> Duration {
        self.window
    }
}

/// A tool call in flight; see [`Beacon::call`].
#[derive(Debug)]
pub struct Call(Arc<Beacon>);

impl Call {
    pub(crate) fn beacon(&self) -> &Arc<Beacon> {
        &self.0
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.0.shared.pulse.send_modify(|pulse| {
            pulse.at = Instant::now();
            pulse.in_flight = pulse.in_flight.saturating_sub(1);
        });
        self.0.touch();
    }
}

/// How often a busy principal's heartbeat file is touched.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(1);

/// The principal's heartbeat: a file beside its audit journal (which is the
/// principal's own) whose modification time is its last call through any
/// process sharing that state. A watcher whose window has run out checks
/// it, so one principal served by two processes (or a client that came back
/// through a new one) is not cancelled by the process it stopped using.
pub fn heartbeat_path(audit: &OrderJournal) -> std::path::PathBuf {
    let mut path = audit.path().as_os_str().to_owned();
    path.push(".alive");
    path.into()
}

#[cfg(unix)]
fn unix_nofollow_flags() -> Option<i32> {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    return Some(0x0100 | 0x0004); // O_NOFOLLOW | O_NONBLOCK
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return Some(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    )))]
    return None;
}

fn touch(path: &std::path::Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        if let Some(flags) = unix_nofollow_flags() {
            options.custom_flags(flags);
        }
    }
    options
        .open(path)?
        .set_modified(std::time::SystemTime::now())
}

fn heard_at(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// What remains of the window since the principal was last heard from by
/// any process, if anything does.
fn heard_within(path: &std::path::Path, window: Duration) -> Option<Duration> {
    let since = heard_at(path)?.elapsed().unwrap_or_default();
    window.checked_sub(since).filter(|left| !left.is_zero())
}

/// The beacons of one process's principals, by name. Servers built over the
/// same backend share one, so that a policy reload finds the generation it
/// replaces.
type AccountSweeps = Arc<Mutex<BTreeMap<(String, String), watch::Sender<bool>>>>;

#[derive(Debug, Clone, Default)]
pub struct Liveness {
    beacons: Arc<Mutex<BTreeMap<String, Weak<Beacon>>>>,
    sweeps: Arc<Mutex<BTreeMap<String, watch::Sender<bool>>>>,
    account_sweeps: AccountSweeps,
}

impl Liveness {
    /// Arm the principal's switch for `window`, or disarm it when there is
    /// none. The generation already armed under the name is retired, and its
    /// timer carried over.
    pub(crate) fn arm(&self, reaper: Reaper, window: Option<Duration>) -> Option<Arc<Beacon>> {
        let principal_name = reaper.principal.name.clone();
        let (previous, removed_sweeps) = {
            let mut beacons = self.beacons.lock();
            beacons.retain(|_, beacon| beacon.strong_count() > 0);
            let previous = beacons
                .remove(&principal_name)
                .and_then(|beacon| beacon.upgrade());
            if let Some(previous) = &previous {
                previous.retire();
            }
            if let Some(cancel) = self.sweeps.lock().remove(&principal_name) {
                let _ = cancel.send(true);
            }
            // Cancel account-level sweeps for accounts granted by the new policy.
            {
                let mut account_sweeps = self.account_sweeps.lock();
                let regranted: Vec<(String, String)> = account_sweeps
                    .keys()
                    .filter(|(name, acct)| {
                        name == &principal_name
                            && ((acct == "*" && reaper.principal.all_accounts)
                                || (acct != "*" && reaper.principal.grants_account(acct)))
                    })
                    .cloned()
                    .collect();
                for key in regranted {
                    if let Some(cancel) = account_sweeps.remove(&key) {
                        let _ = cancel.send(true);
                    }
                }
            }
            let mut removed_sweeps = Vec::new();
            if let Some(prev) = &previous {
                let prev_window = prev.window;
                if prev.reaper.principal.all_accounts && !reaper.principal.all_accounts {
                    let mut scoped = prev.reaper.clone();
                    scoped.only_removed_from = Some(reaper.principal.clone());
                    scoped.only_account = None;
                    let (cancel_tx, cancel_rx) = watch::channel(false);
                    let key = (principal_name.clone(), "*".to_owned());
                    if let Some(old) = self
                        .account_sweeps
                        .lock()
                        .insert(key.clone(), cancel_tx.clone())
                    {
                        let _ = old.send(true);
                    }
                    removed_sweeps.push((key, scoped, prev_window, cancel_tx, cancel_rx));
                } else {
                    for account in &prev.reaper.principal.accounts {
                        if !reaper.principal.grants_account(account) {
                            let mut scoped = prev.reaper.clone();
                            scoped.only_removed_from = None;
                            scoped.only_account = Some(account.clone());
                            let (cancel_tx, cancel_rx) = watch::channel(false);
                            let key = (principal_name.clone(), account.clone());
                            if let Some(old) = self
                                .account_sweeps
                                .lock()
                                .insert(key.clone(), cancel_tx.clone())
                            {
                                let _ = old.send(true);
                            }
                            removed_sweeps.push((key, scoped, prev_window, cancel_tx, cancel_rx));
                        }
                    }
                }
            }
            let result = window.map(|window| {
                let is_fresh = previous.is_none();
                let shared = previous
                    .as_ref()
                    .map(|prev| prev.shared.clone())
                    .unwrap_or_else(|| {
                        let (pulse, _) = watch::channel(Pulse {
                            at: Instant::now(),
                            in_flight: 0,
                        });
                        Arc::new(SharedPulse { pulse })
                    });
                let (retired, retired_rx) = watch::channel(false);
                let (fired, firings) = watch::channel(0);
                let fired_since_last_pulse = Arc::new(AtomicBool::new(false));
                let heartbeat = heartbeat_path(&reaper.audit);
                let beacon = Arc::new(Beacon {
                    window,
                    reaper: reaper.clone(),
                    shared: shared.clone(),
                    retired,
                    heartbeat: heartbeat.clone(),
                    touched: Mutex::new(None),
                    touch_in_flight: Arc::new(AtomicBool::new(false)),
                    firings,
                    fired_since_last_pulse: fired_since_last_pulse.clone(),
                });
                if is_fresh {
                    beacon.touch();
                }
                beacons.insert(principal_name.clone(), Arc::downgrade(&beacon));
                (
                    beacon,
                    shared,
                    retired_rx,
                    heartbeat,
                    fired,
                    fired_since_last_pulse,
                    window,
                )
            });
            (result, removed_sweeps)
        };
        for (key, scoped, prev_window, cancel_tx, cancel_rx) in removed_sweeps {
            let account_sweeps = self.account_sweeps.clone();
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    tracing::warn!(
                        principal = %key.0,
                        account = %key.1,
                        "account removed from policy while dead-man switch was armed; \
                         sweeping working orders"
                    );
                    runtime.spawn(async move {
                        cancel_until_clear(&scoped, prev_window, cancel_rx).await;
                        let mut map = account_sweeps.lock();
                        if map
                            .get(&key)
                            .is_some_and(|cur| cur.same_channel(&cancel_tx))
                        {
                            map.remove(&key);
                        }
                    });
                }
                Err(_) => tracing::error!(
                    principal = %key.0,
                    "no Tokio runtime to sweep working orders for removed account"
                ),
            }
        }
        let (beacon, shared, retired_rx, heartbeat, fired, fired_since_last_pulse, window) =
            previous?;
        let watching = shared.pulse.subscribe();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(watch_silence(
                    watching,
                    retired_rx,
                    window,
                    reaper,
                    heartbeat,
                    fired,
                    fired_since_last_pulse,
                ));
            }
            Err(_) => tracing::error!(
                principal = %principal_name,
                "the dead-man switch needs a Tokio runtime and is not armed"
            ),
        }
        Some(beacon)
    }

    /// Retire any armed principals not present in `kept` (e.g. after a
    /// policy reload removed or revoked them). Never silently disarms: logs
    /// a warning and checks/cancels any remaining working orders.
    pub(crate) fn retire_missing(&self, kept: &HashSet<String>) {
        let removed: Vec<Arc<Beacon>> = {
            let mut beacons = self.beacons.lock();
            beacons.retain(|_, beacon| beacon.strong_count() > 0);
            let names: Vec<String> = beacons
                .keys()
                .filter(|name| !kept.contains(*name))
                .cloned()
                .collect();
            names
                .into_iter()
                .filter_map(|name| beacons.remove(&name).and_then(|b| b.upgrade()))
                .collect()
        };
        for beacon in removed {
            beacon.retire();
            let name = beacon.reaper.principal.name.clone();
            let window = beacon.window;
            let reaper = beacon.reaper.clone();
            tracing::warn!(
                principal = %name,
                window_secs = window.as_secs(),
                "principal removed from policy while dead-man switch was armed; \
                 checking for working orders to cancel"
            );
            self.spawn_sweep(reaper, window);
        }
    }

    /// Trigger a cancellable sweep after a detached write finishes on a
    /// beacon that was retired while the write was in flight.
    pub(crate) fn sweep_after_retired_write(&self, reaper: Reaper, window: Duration) {
        let principal_name = reaper.principal.name.clone();
        let scoped = {
            let mut beacons = self.beacons.lock();
            beacons.retain(|_, b| b.strong_count() > 0);
            match beacons.get(&principal_name).and_then(Weak::upgrade) {
                None => Some((reaper, None)),
                Some(current) => {
                    let removed_all =
                        reaper.principal.all_accounts && !current.reaper.principal.all_accounts;
                    let removed_any = reaper
                        .principal
                        .accounts
                        .iter()
                        .any(|a| !current.reaper.principal.grants_account(a));
                    if removed_all || removed_any {
                        let mut scoped = reaper;
                        scoped.only_removed_from = Some(current.reaper.principal.clone());
                        scoped.only_account = None;
                        Some((scoped, Some((principal_name.clone(), "*".to_owned()))))
                    } else {
                        None
                    }
                }
            }
        };
        let Some((scoped, account_key)) = scoped else {
            return;
        };
        match account_key {
            None => self.spawn_sweep(scoped, window),
            Some(key) => {
                let (cancel_tx, cancel_rx) = watch::channel(false);
                if let Some(old) = self
                    .account_sweeps
                    .lock()
                    .insert(key.clone(), cancel_tx.clone())
                {
                    let _ = old.send(true);
                }
                let account_sweeps = self.account_sweeps.clone();
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move {
                        cancel_until_clear(&scoped, window, cancel_rx).await;
                        let mut map = account_sweeps.lock();
                        if map
                            .get(&key)
                            .is_some_and(|cur| cur.same_channel(&cancel_tx))
                        {
                            map.remove(&key);
                        }
                    });
                }
            }
        }
    }

    fn spawn_sweep(&self, reaper: Reaper, window: Duration) {
        let name = reaper.principal.name.clone();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        if let Some(old) = self.sweeps.lock().insert(name.clone(), cancel_tx.clone()) {
            let _ = old.send(true);
        }
        let sweeps = self.sweeps.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    cancel_until_clear(&reaper, window, cancel_rx).await;
                    let mut map = sweeps.lock();
                    if map
                        .get(&name)
                        .is_some_and(|cur| cur.same_channel(&cancel_tx))
                    {
                        map.remove(&name);
                    }
                });
            }
            Err(_) => tracing::error!(
                principal = %name,
                "no Tokio runtime to sweep working orders for removed principal"
            ),
        }
    }

    #[cfg(test)]
    pub(crate) fn armed_count_for_test(&self) -> usize {
        let mut beacons = self.beacons.lock();
        beacons.retain(|_, beacon| beacon.strong_count() > 0);
        beacons.len()
    }
}

/// Wait out the principal's silence and cancel its orders, until its beacon
/// is retired or dropped. Each firing is counted in `fired`.
async fn watch_silence(
    mut pulse: watch::Receiver<Pulse>,
    mut retired: watch::Receiver<bool>,
    window: Duration,
    reaper: Reaper,
    heartbeat: std::path::PathBuf,
    fired: watch::Sender<u64>,
    fired_since_last_pulse: Arc<AtomicBool>,
) {
    loop {
        if *retired.borrow_and_update() {
            return;
        }
        let seen = *pulse.borrow_and_update();
        // With calls in flight the principal is not silent: only the end of
        // one can move the deadline.
        let expired = if seen.in_flight == 0 {
            tokio::select! {
                _ = retired.changed() => return,
                changed = pulse.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    false
                }
                () = tokio::time::sleep_until(seen.at + window) => true,
            }
        } else {
            tokio::select! {
                _ = retired.changed() => return,
                changed = pulse.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
            false
        };
        // A call that landed as the window ran out is not silence.
        if !expired || *retired.borrow() || pulse.has_changed().unwrap_or(true) {
            continue;
        }
        // Nor is a call through another process serving the principal:
        // wait out the window from that one instead.
        let path = heartbeat.clone();
        let heard = tokio::task::spawn_blocking(move || heard_within(&path, window))
            .await
            .ok()
            .flatten();
        if let Some(left) = heard {
            tokio::select! {
                _ = retired.changed() => return,
                changed = pulse.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = tokio::time::sleep(left) => {}
            }
            continue;
        }
        let acted = tokio::select! {
            _ = retired.changed() => return,
            acted = cancel_in_silence(&mut pulse, &reaper, window) => acted,
        };
        if !acted {
            fired_since_last_pulse.store(true, Ordering::Release);
        }
        fired.send_modify(|count| *count += 1);
        if acted {
            continue;
        }
        // Fired: quiet until the principal next acts.
        tokio::select! {
            _ = retired.changed() => return,
            changed = pulse.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

/// Cancel the principal's working orders, retrying failed passes with
/// capped exponential backoff while working orders remain uncancelled;
/// returns whether the principal acted meanwhile, ending the silence.
async fn cancel_in_silence(
    pulse: &mut watch::Receiver<Pulse>,
    reaper: &Reaper,
    window: Duration,
) -> bool {
    let mut delay = RETRY_AFTER;
    let mut attempt: u32 = 0;
    loop {
        attempt = attempt.saturating_add(1);
        if !reaper.fire(window).await {
            return false;
        }
        tracing::warn!(
            principal = %reaper.principal.name,
            attempt,
            retry_secs = delay.as_secs(),
            "dead-man cancel pass left working orders uncancelled or unreadable; retrying"
        );
        tokio::select! {
            _ = pulse.changed() => return true,
            () = tokio::time::sleep(delay) => {}
        }
        delay = delay.saturating_mul(2).min(MAX_RETRY_AFTER);
    }
}

/// Cancel working orders for a principal removed from policy, retrying with
/// capped exponential backoff until no working orders remain uncancelled or
/// `cancel` fires (because the principal was re-armed).
async fn cancel_until_clear(reaper: &Reaper, window: Duration, mut cancel: watch::Receiver<bool>) {
    let mut delay = RETRY_AFTER;
    let mut attempt: u32 = 0;
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        attempt = attempt.saturating_add(1);
        let more = tokio::select! {
            _ = cancel.changed() => return,
            more = reaper.fire(window) => more,
        };
        if !more {
            return;
        }
        tracing::warn!(
            principal = %reaper.principal.name,
            attempt,
            retry_secs = delay.as_secs(),
            "removed principal still has working orders or unreadable venue; retrying"
        );
        tokio::select! {
            _ = cancel.changed() => return,
            () = tokio::time::sleep(delay) => {}
        }
        delay = delay.saturating_mul(2).min(MAX_RETRY_AFTER);
    }
}

/// What the switch needs to cancel a principal's orders, apart from the
/// server: holding the server itself would keep the switch alive forever.
#[derive(Debug, Clone)]
pub(crate) struct Reaper {
    pub(crate) principal: Arc<PrincipalPolicy>,
    pub(crate) audit: OrderJournal,
    pub(crate) backend: Backend,
    /// When set, restrict sweeps to accounts NOT granted by this replacement policy.
    pub(crate) only_removed_from: Option<Arc<PrincipalPolicy>>,
    /// When set, restrict sweeps strictly to this single account.
    pub(crate) only_account: Option<String>,
}

/// What a principal's audit records say it placed on one account.
#[derive(Debug, Default, PartialEq, Eq)]
struct Placed {
    /// Venue order ids that completed dispatches recorded.
    ids: HashSet<String>,
    /// Order tags of dispatches that recorded no id.
    tags: HashSet<String>,
}

/// The orders `records` show the principal placing, by account it may act
/// on. A submission that provably produced no order is left out.
fn placed(records: &[SubmissionRecord], policy: &PrincipalPolicy) -> BTreeMap<String, Placed> {
    let mut accounts = BTreeMap::<String, Placed>::new();
    for record in records
        .iter()
        .filter(|record| crate::guardrails::counts(record))
    {
        let arguments = &record.request["arguments"];
        let Some(account) = arguments["account_hash"]
            .as_str()
            .filter(|account| policy.grants_account(account))
        else {
            continue;
        };
        let id = match &record.outcome {
            Some(SubmissionOutcome::Accepted { order_id }) => order_id.clone(),
            Some(SubmissionOutcome::Reconciled { evidence }) => match Dispatch::parse(evidence) {
                Some(Dispatch::Completed { order_id }) => order_id,
                _ => None,
            },
            _ => None,
        };
        let placed = accounts.entry(account.to_owned()).or_default();
        match (id, arguments["order"]["tag"].as_str()) {
            (Some(id), _) => {
                placed.ids.insert(id);
            }
            (None, Some(tag)) => {
                placed.tags.insert(tag.to_owned());
            }
            (None, None) => {}
        }
    }
    accounts
}

/// The ids to cancel among `orders` for what the principal `placed`: an
/// order of it that is still working, or, under one of its orders that is
/// not (a filled entry), the working orders beneath. Cancelling an order
/// takes its children with it, and one already being cancelled is left.
fn working(orders: Vec<Order>, placed: &Placed) -> Vec<String> {
    fn walk(order: Order, owned: bool, placed: &Placed, found: &mut Vec<String>) {
        let owned = owned
            || order
                .order_id
                .as_ref()
                .is_some_and(|id| placed.ids.contains(id))
            || order
                .tag
                .as_ref()
                .is_some_and(|tag| placed.tags.contains(tag));
        if owned
            && order.status.is_none_or(|status| !status.is_terminal())
            && let Some(id) = order.order_id
        {
            if order.status != Some(OrderStatus::PendingCancel) && !found.contains(&id) {
                found.push(id);
            }
            return;
        }
        for child in order.child_order_strategies {
            walk(child, owned, placed, found);
        }
    }
    let mut found = Vec::new();
    for order in orders {
        walk(order, false, placed, &mut found);
    }
    found
}

impl Reaper {
    /// Cancel every working order the principal placed and record it.
    /// Returns whether another pass is worth making: something could not be
    /// read or cancelled.
    async fn fire(&self, window: Duration) -> bool {
        let name = &self.principal.name;
        let mut unread = Vec::new();
        let mut cancels = Vec::new();
        match self.working_orders(&mut unread).await {
            Ok(orders) => {
                for (account, order_id) in orders {
                    let outcome = self.backend.cancel_order(&account, &order_id).await;
                    cancels.push((account, order_id, outcome));
                }
            }
            Err(e) => unread.push(e),
        }
        if cancels.is_empty() && unread.is_empty() {
            tracing::debug!(principal = %name, "the dead-man switch found no working order");
            return false;
        }
        let failed = !unread.is_empty() || cancels.iter().any(|(_, _, outcome)| outcome.is_err());
        let orders: Vec<Value> = cancels
            .iter()
            .map(|(account, order_id, outcome)| match outcome {
                Ok(()) => json!({"accountHash": account, "orderId": order_id,
                    "outcome": "canceled"}),
                Err(e) => json!({"accountHash": account, "orderId": order_id,
                    "outcome": "failed", "code": e.code, "message": e.message}),
            })
            .collect();
        let unread: Vec<String> = unread.iter().map(|e| e.message.clone()).collect();
        tracing::warn!(
            principal = %name,
            window_secs = window.as_secs(),
            canceled = cancels.iter().filter(|(_, _, o)| o.is_ok()).count(),
            failed = cancels.iter().filter(|(_, _, o)| o.is_err()).count(),
            unread = unread.len(),
            "the dead-man switch fired: the principal went silent"
        );
        metrics::counter!(
            crate::metrics::DEAD_MAN_FIRINGS_TOTAL,
            "outcome" => if failed { "failed" } else { "canceled" },
        )
        .increment(1);
        let payload = json!({"windowSecs": window.as_secs(), "orders": orders, "unread": unread});
        if let Err(e) = self.audit.record_event(EVENT_KIND, name, payload).await {
            tracing::error!(principal = %name, error = %e, "the dead-man firing was not audited");
        }
        failed
    }

    /// The `(account, order id)` pairs to cancel. A venue read that fails is
    /// added to `unread` and the other accounts are still searched.
    async fn working_orders(
        &self,
        unread: &mut Vec<ToolFailure>,
    ) -> Result<Vec<(String, String)>, ToolFailure> {
        let lookback = jiff::SignedDuration::from_hours(ORDER_LOOKBACK_DAYS * 24);
        let records = self
            .audit
            .records_since(
                &self.principal.name,
                (self.audit.database().clock().now() - lookback).as_millisecond(),
            )
            .await?;
        let mut accounts = placed(&records, &self.principal);
        if let Some(current) = &self.only_removed_from {
            accounts.retain(|account, _| !current.grants_account(account));
        }
        if let Some(only) = &self.only_account {
            accounts.retain(|account, _| account == only);
        }
        if accounts.is_empty() {
            return Ok(Vec::new());
        }
        let now = self.backend.now().await?;
        let params = OrdersParams::new(now - lookback, now);
        let mut found = Vec::new();
        for (account, placed) in accounts {
            match self.backend.account_orders(&account, &params).await {
                Ok(orders) => found.extend(
                    working(orders, &placed)
                        .into_iter()
                        .map(|id| (account.clone(), id)),
                ),
                Err(e) => unread.push(e),
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::FailureCode;

    fn policy(accounts: &[&str]) -> PrincipalPolicy {
        serde_json::from_value(json!({"name": "desk", "token_sha256": "a".repeat(64),
            "tools": ["place_order"], "accounts": accounts, "max_quantity": "10",
            "max_notional": "1000", "price_collar_bps": 500, "dead_man_secs": 60}))
        .unwrap()
    }

    fn record(
        operation: &str,
        account: &str,
        tag: Option<&str>,
        outcome: Option<SubmissionOutcome>,
    ) -> SubmissionRecord {
        SubmissionRecord {
            attempt_id: uuid::Uuid::new_v4().to_string(),
            account: "desk".into(),
            operation: operation.into(),
            request: json!({"arguments": {"account_hash": account, "order": {"tag": tag}}}),
            created_at: 0,
            outcome,
            dedup_key: None,
            armed: true,
        }
    }

    fn completed(order_id: Option<&str>) -> Option<SubmissionOutcome> {
        Some(SubmissionOutcome::Reconciled {
            evidence: Dispatch::Completed {
                order_id: order_id.map(str::to_owned),
            }
            .evidence(),
        })
    }

    fn order(value: Value) -> Order {
        serde_json::from_value(value).unwrap()
    }

    /// The switch looks for the principal's orders among the submissions of
    /// the last [`ORDER_LOOKBACK_DAYS`] by the audit journal's clock: one
    /// placed exactly that long ago is looked for at the venue, one a
    /// millisecond older is not.
    #[tokio::test]
    async fn the_switch_reads_placements_of_exactly_the_lookback_by_the_journals_clock() {
        use rustyschwab::auth::{FileTokenStore, TokenSet, TokenStore, TokenStoreKind};
        use rustyschwab::clock::ManualClock;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let venue = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/trader/v1/accounts/A/orders"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&venue)
            .await;
        let placed_at = jiff::Timestamp::from_millisecond(1_800_000_000_000).unwrap();
        let clock = Arc::new(ManualClock::new(placed_at));
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("tokens.json");
        FileTokenStore::new(tokens.clone())
            .save(&TokenSet::new(
                "synthetic".into(),
                "synthetic".into(),
                "".into(),
                "Bearer".into(),
                1800,
                "".into(),
                jiff::Timestamp::now(),
            ))
            .unwrap();
        let mut client = rustyschwab::ClientConfig::default();
        client.base_url = venue.uri();
        client.rate_limit.enabled = false;
        client.clock = clock.clone();
        let client = rustyschwab::SchwabClient::new(
            rustyschwab::config::ConfigBuilder::new()
                .oauth(rustyschwab::OAuthConfig {
                    app_key: "k".repeat(32),
                    app_secret: "s".repeat(16),
                    token_store_kind: TokenStoreKind::File,
                    tokens_file: tokens,
                    auto_refresh: false,
                    ..Default::default()
                })
                .client(client)
                .streaming(None)
                .build()
                .unwrap(),
        )
        .unwrap();
        let audit = OrderJournal::with_clock(dir.path().join("desk.json"), clock.clone());
        let id = audit
            .begin_once(
                "desk",
                "place_order",
                json!({"arguments": {"account_hash": "A", "order": {"tag": "t1"}}}),
                None,
            )
            .await
            .unwrap();
        audit
            .finish(
                &id,
                SubmissionOutcome::Accepted {
                    order_id: Some("7".into()),
                },
            )
            .await
            .unwrap();
        let reaper = Reaper {
            principal: Arc::new(policy(&["A"])),
            audit,
            backend: Backend::Live(Arc::new(client)),
            only_removed_from: None,
            only_account: None,
        };
        let lookback = jiff::SignedDuration::from_hours(ORDER_LOOKBACK_DAYS * 24);
        for (at, reads) in [
            (placed_at + lookback, 1),
            (
                placed_at + lookback + jiff::SignedDuration::from_millis(1),
                1,
            ),
        ] {
            clock.set(at);
            let mut unread = Vec::new();
            assert!(reaper.working_orders(&mut unread).await.unwrap().is_empty());
            assert!(unread.is_empty(), "{unread:?}");
            let listed = venue
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path() == "/trader/v1/accounts/A/orders")
                .count();
            assert_eq!(listed, reads, "at {at}");
        }
    }

    /// An order is the principal's by the id its dispatch recorded, or, when
    /// none was recorded, by its tag; a submission that produced nothing,
    /// another operation and an account the principal lacks are not.
    #[test]
    fn orders_are_attributed_by_recorded_id_or_by_tag() {
        let failed = Some(SubmissionOutcome::Reconciled {
            evidence: Dispatch::Failed {
                code: Some(FailureCode::RiskDenied),
            }
            .evidence(),
        });
        let lost = Some(SubmissionOutcome::Reconciled {
            evidence: Dispatch::Failed {
                code: Some(FailureCode::ReconciliationRequired),
            }
            .evidence(),
        });
        let records = [
            record("place_order", "A", Some("t1"), completed(Some("101"))),
            record("replace_order", "A", Some("t2"), completed(Some("102"))),
            record("place_order", "A", Some("t3"), completed(None)),
            record("place_order", "A", Some("t4"), None),
            record("place_order", "A", Some("t5"), lost),
            record("place_order", "A", Some("t6"), failed),
            record(
                "place_order",
                "A",
                Some("t7"),
                Some(SubmissionOutcome::Rejected),
            ),
            record("cancel_order", "A", None, completed(Some("103"))),
            record("place_order", "B", Some("t8"), completed(Some("104"))),
            record("place_order", "C", None, None),
        ];
        let accounts = placed(&records, &policy(&["A", "C"]));
        let strings = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(
            accounts["A"],
            Placed {
                ids: strings(&["101", "102"]),
                tags: strings(&["t3", "t4", "t5"]),
            }
        );
        assert_eq!(accounts["C"], Placed::default());
        assert!(!accounts.contains_key("B"), "an account it is not granted");
    }

    /// Only working orders of the principal are chosen: others', finished
    /// ones and ones already being cancelled are not, and a working child
    /// under a finished entry of the principal is.
    #[test]
    fn only_the_principals_working_orders_are_chosen() {
        let placed = Placed {
            ids: [
                "1".to_owned(),
                "2".to_owned(),
                "3".to_owned(),
                "5".to_owned(),
            ]
            .into(),
            tags: ["mine".to_owned()].into(),
        };
        let orders = vec![
            order(json!({"orderId": "1", "status": "WORKING"})),
            order(json!({"orderId": "2", "status": "FILLED"})),
            order(json!({"orderId": "3", "status": "PENDING_CANCEL"})),
            order(json!({"orderId": "4", "status": "WORKING"})),
            order(json!({"orderId": "6", "status": "QUEUED", "tag": "mine"})),
            order(json!({"orderId": "7", "status": "WORKING", "tag": "theirs"})),
            order(
                json!({"orderId": "5", "status": "FILLED", "childOrderStrategies": [
                {"orderId": "8", "status": "WORKING"},
                {"orderId": "9", "status": "CANCELED"}]}),
            ),
            order(
                json!({"orderId": "10", "status": "WORKING", "childOrderStrategies": [
                {"orderId": "11", "status": "WORKING"}]}),
            ),
            order(
                json!({"tag": "mine", "orderStrategyType": "OCO", "childOrderStrategies": [
                {"orderId": "12", "status": "WORKING"},
                {"orderId": "13", "status": "PENDING_CANCEL"}]}),
            ),
        ];
        assert_eq!(working(orders, &placed), ["1", "6", "8", "12"]);
    }

    /// The status reports the window and what is left of it.
    #[test]
    fn the_beacon_counts_down_and_resets_on_a_call() {
        let dir = tempfile::tempdir().unwrap();
        let dummy = rustyschwab::SchwabClient::new(
            rustyschwab::config::ConfigBuilder::new()
                .oauth(rustyschwab::OAuthConfig {
                    app_key: "x".repeat(32),
                    app_secret: "y".repeat(16),
                    tokens_file: dir.path().join("tokens.json"),
                    ..rustyschwab::OAuthConfig::default()
                })
                .streaming(None)
                .build()
                .unwrap(),
        )
        .unwrap();
        let audit = OrderJournal::new(dir.path().join("audit.json"));
        let reaper = Reaper {
            principal: Arc::new(crate::policy::tests::policy()),
            audit,
            backend: Backend::Live(Arc::new(dummy)),
            only_removed_from: None,
            only_account: None,
        };
        let heartbeat = dir.path().join("audit.alive");
        let beacon = |silent: u64| {
            let (pulse, _) = watch::channel(Pulse {
                at: Instant::now() - Duration::from_secs(silent),
                in_flight: 0,
            });
            Arc::new(Beacon {
                window: Duration::from_secs(60),
                reaper: reaper.clone(),
                shared: Arc::new(SharedPulse { pulse }),
                retired: watch::channel(false).0,
                heartbeat: heartbeat.clone(),
                touched: Mutex::new(None),
                touch_in_flight: Arc::new(AtomicBool::new(false)),
                firings: watch::channel(0).1,
                fired_since_last_pulse: Arc::new(AtomicBool::new(false)),
            })
        };
        assert_eq!(
            beacon(0).status(),
            DeadManStatus {
                window_secs: 60,
                seconds_left: 60
            }
        );
        let silent = beacon(25);
        assert_eq!(silent.status().seconds_left, 35);
        drop(silent.call());
        assert_eq!(silent.status().seconds_left, 60);
        assert_eq!(beacon(90).status().seconds_left, 0);
        // The call was heard by every process sharing the heartbeat.
        assert!(heard_within(&heartbeat, Duration::from_secs(60)).is_some());
        assert!(heard_within(&heartbeat, Duration::ZERO).is_none());
    }

    /// Retiring one beacon for a policy reload while a call is in flight
    /// preserves the active call count in the replacement watcher.
    #[tokio::test]
    async fn in_flight_call_state_survives_liveness_reload() {
        let dir = tempfile::tempdir().unwrap();
        let dummy = rustyschwab::SchwabClient::new(
            rustyschwab::config::ConfigBuilder::new()
                .oauth(rustyschwab::OAuthConfig {
                    app_key: "x".repeat(32),
                    app_secret: "y".repeat(16),
                    tokens_file: dir.path().join("tokens.json"),
                    ..rustyschwab::OAuthConfig::default()
                })
                .streaming(None)
                .build()
                .unwrap(),
        )
        .unwrap();
        let audit = OrderJournal::new(dir.path().join("audit.json"));
        let reaper = Reaper {
            principal: Arc::new(crate::policy::tests::policy()),
            audit,
            backend: Backend::Live(Arc::new(dummy)),
            only_removed_from: None,
            only_account: None,
        };
        let liveness = Liveness::default();
        let first = liveness
            .arm(reaper.clone(), Some(Duration::from_secs(30)))
            .unwrap();
        let in_flight = first.call();
        assert_eq!(first.shared.pulse.borrow().in_flight, 1);

        let second = liveness.arm(reaper, Some(Duration::from_secs(45))).unwrap();
        assert!(*first.retired.borrow());
        assert_eq!(second.shared.pulse.borrow().in_flight, 1);
        drop(in_flight);
        assert_eq!(second.shared.pulse.borrow().in_flight, 0);
    }

    #[cfg(unix)]
    #[test]
    fn heartbeat_touch_refuses_symlinks_and_sets_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("audit.alive");
        touch(&file).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let target = dir.path().join("victim");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.path().join("link.alive");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(touch(&link).is_err(), "symlink heartbeat must be refused");
    }

    #[tokio::test]
    async fn retire_missing_retires_removed_principals() {
        let dir = tempfile::tempdir().unwrap();
        let dummy = rustyschwab::SchwabClient::new(
            rustyschwab::config::ConfigBuilder::new()
                .oauth(rustyschwab::OAuthConfig {
                    app_key: "x".repeat(32),
                    app_secret: "y".repeat(16),
                    tokens_file: dir.path().join("tokens.json"),
                    ..rustyschwab::OAuthConfig::default()
                })
                .streaming(None)
                .build()
                .unwrap(),
        )
        .unwrap();
        let audit = OrderJournal::new(dir.path().join("audit.json"));
        let reaper = Reaper {
            principal: Arc::new(crate::policy::tests::policy()),
            audit,
            backend: Backend::Live(Arc::new(dummy)),
            only_removed_from: None,
            only_account: None,
        };
        let liveness = Liveness::default();
        let beacon = liveness.arm(reaper, Some(Duration::from_secs(30))).unwrap();
        liveness.retire_missing(&HashSet::new());
        assert!(*beacon.retired.borrow());
        assert!(liveness.beacons.lock().is_empty());
    }

    #[tokio::test]
    async fn arm_touches_heartbeat_only_for_fresh_beacon_and_cancels_prior_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let dummy = rustyschwab::SchwabClient::new(
            rustyschwab::config::ConfigBuilder::new()
                .oauth(rustyschwab::OAuthConfig {
                    app_key: "x".repeat(32),
                    app_secret: "y".repeat(16),
                    tokens_file: dir.path().join("tokens.json"),
                    ..rustyschwab::OAuthConfig::default()
                })
                .streaming(None)
                .build()
                .unwrap(),
        )
        .unwrap();
        let audit = OrderJournal::new(dir.path().join("audit.json"));
        let heartbeat = heartbeat_path(&audit);
        std::fs::create_dir_all(heartbeat.parent().unwrap()).unwrap();
        let reaper = Reaper {
            principal: Arc::new(crate::policy::tests::policy()),
            audit,
            backend: Backend::Live(Arc::new(dummy)),
            only_removed_from: None,
            only_account: None,
        };
        let liveness = Liveness::default();
        let _first = liveness
            .arm(reaper.clone(), Some(Duration::from_secs(30)))
            .unwrap();
        // Wait for initial touch to land, then backdate heartbeat file.
        for _ in 0..50 {
            if heartbeat.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let old_time = std::time::SystemTime::now() - Duration::from_secs(120);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&heartbeat)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let before = heard_at(&heartbeat).unwrap();

        // Reloading an existing principal must NOT touch the heartbeat file.
        let _reloaded = liveness
            .arm(reaper.clone(), Some(Duration::from_secs(45)))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(heard_at(&heartbeat).unwrap(), before);

        // Retire missing registers a sweep token; re-arming cancels it.
        liveness.retire_missing(&HashSet::new());
        let cancel_rx = liveness
            .sweeps
            .lock()
            .get(&reaper.principal.name)
            .map(|tx| tx.subscribe());
        let _rearmed = liveness.arm(reaper, Some(Duration::from_secs(30))).unwrap();
        if let Some(rx) = cancel_rx {
            assert!(*rx.borrow(), "re-arming must cancel any prior sweep");
        }
    }

    #[tokio::test]
    async fn outlive_client_exits_immediately_when_already_fired() {
        let dir = tempfile::tempdir().unwrap();
        let dummy = rustyschwab::SchwabClient::new(
            rustyschwab::config::ConfigBuilder::new()
                .oauth(rustyschwab::OAuthConfig {
                    app_key: "x".repeat(32),
                    app_secret: "y".repeat(16),
                    tokens_file: dir.path().join("tokens.json"),
                    ..rustyschwab::OAuthConfig::default()
                })
                .streaming(None)
                .build()
                .unwrap(),
        )
        .unwrap();
        let audit = OrderJournal::new(dir.path().join("audit.json"));
        let reaper = Reaper {
            principal: Arc::new(crate::policy::tests::policy()),
            audit,
            backend: Backend::Live(Arc::new(dummy)),
            only_removed_from: None,
            only_account: None,
        };
        let beacon = Arc::new(Beacon {
            window: Duration::from_secs(60),
            reaper,
            shared: Arc::new(SharedPulse {
                pulse: watch::channel(Pulse {
                    at: Instant::now(),
                    in_flight: 0,
                })
                .0,
            }),
            retired: watch::channel(false).0,
            heartbeat: dir.path().join("audit.alive"),
            touched: Mutex::new(None),
            touch_in_flight: Arc::new(AtomicBool::new(false)),
            firings: watch::channel(0).1,
            fired_since_last_pulse: Arc::new(AtomicBool::new(true)),
        });
        tokio::time::timeout(Duration::from_millis(200), beacon.outlive_client())
            .await
            .expect("outlive_client must return immediately when already fired");
        // A new call clears fired_since_last_pulse.
        drop(beacon.call());
        assert!(!beacon.fired_since_last_pulse.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn reload_removing_account_sweeps_removed_account_only() {
        use rustyschwab::auth::{FileTokenStore, TokenSet, TokenStore, TokenStoreKind};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let venue = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/trader/v1/accounts/B/orders"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"orderId": "202", "status": "WORKING"}
            ])))
            .mount(&venue)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/trader/v1/accounts/B/orders/202"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&venue)
            .await;
        Mock::given(method("GET"))
            .and(path("/trader/v1/accounts/A/orders"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"orderId": "101", "status": "WORKING"}
            ])))
            .expect(0)
            .mount(&venue)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("tokens.json");
        FileTokenStore::new(tokens.clone())
            .save(&TokenSet::new(
                "synthetic".into(),
                "synthetic".into(),
                "".into(),
                "Bearer".into(),
                1800,
                "".into(),
                jiff::Timestamp::now(),
            ))
            .unwrap();
        let mut client = rustyschwab::ClientConfig::default();
        client.base_url = venue.uri();
        client.rate_limit.enabled = false;
        let client = Arc::new(
            rustyschwab::SchwabClient::new(
                rustyschwab::config::ConfigBuilder::new()
                    .oauth(rustyschwab::OAuthConfig {
                        app_key: "k".repeat(32),
                        app_secret: "s".repeat(16),
                        token_store_kind: TokenStoreKind::File,
                        tokens_file: tokens,
                        auto_refresh: false,
                        ..Default::default()
                    })
                    .client(client)
                    .streaming(None)
                    .build()
                    .unwrap(),
            )
            .unwrap(),
        );
        let audit = OrderJournal::new(dir.path().join("desk.json"));
        let id = audit
            .begin_once(
                "desk",
                "place_order",
                json!({"arguments": {"account_hash": "B", "order": {"tag": "t-b"}}}),
                None,
            )
            .await
            .unwrap();
        audit
            .finish(
                &id,
                SubmissionOutcome::Accepted {
                    order_id: Some("202".into()),
                },
            )
            .await
            .unwrap();

        let liveness = Liveness::default();
        let _initial = liveness
            .arm(
                Reaper {
                    principal: Arc::new(policy(&["A", "B"])),
                    audit: audit.clone(),
                    backend: Backend::Live(client.clone()),
                    only_removed_from: None,
                    only_account: None,
                },
                Some(Duration::from_secs(60)),
            )
            .unwrap();
        let _narrowed = liveness
            .arm(
                Reaper {
                    principal: Arc::new(policy(&["A"])),
                    audit,
                    backend: Backend::Live(client),
                    only_removed_from: None,
                    only_account: None,
                },
                Some(Duration::from_secs(60)),
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        venue.verify().await;
    }
}
