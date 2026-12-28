//! Reading the state, and carrying out operator commands.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use jiff::{SignedDuration, Timestamp};
use rust_decimal::Decimal;
use rustyschwab::execution::{ExecutionStore, IntentState, OrderJournal, SubmissionOutcome};
use rustyschwab::paper::PaperBroker;
use rustyschwab::storage::StateDatabase;
use rustyschwab::types::trading::OrdersParams;
use rustyschwab::{SchwabClient, SchwabConfig};
use rustyschwab_mcp::backend::{Backend, Paper};
use rustyschwab_mcp::delegation::{self, Mode};
use rustyschwab_mcp::policy::PrincipalPolicy;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use crate::config::ConsoleConfig;
use crate::snapshot::{
    ActivityView, ApprovalView, BudgetView, DeadManView, PrincipalView, QuoteView, Snapshot,
};

/// Tool calls a snapshot carries, across principals.
pub const ACTIVITY_SHOWN: usize = 500;

/// How long an approval from the console lasts.
pub const APPROVAL_MINUTES: i64 = 15;

/// Terminal orders shown per account besides the working ones.
const RECENT_ORDERS: usize = 20;

/// Symbols quoted at once.
const MAX_QUOTED: usize = 40;

/// Something the operator asks the console to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Approve the order `digest` that `principal` is waiting on, for
    /// [`APPROVAL_MINUTES`].
    Approve {
        principal: String,
        digest: String,
    },
    /// Refuse it: its approval is revoked for good.
    Deny {
        principal: String,
        digest: String,
    },
    /// Delegate `mode` to `principal` until `until` (absent, until cancelled).
    Delegate {
        principal: String,
        mode: Mode,
        until: Option<Timestamp>,
    },
    /// Withdraw `principal`'s delegation: the policy's own mode again.
    EndDelegation {
        principal: String,
    },
    /// Halt every submission, on every server sharing this state.
    Halt {
        reason: String,
    },
    Resume,
    /// Halt, then cancel every working order on the accounts shown.
    Kill {
        reason: String,
    },
    /// Cancel one working order on `account`.
    CancelOrder {
        account: String,
        order_id: String,
    },
}

/// A principal the console follows.
struct Followed {
    policy: PrincipalPolicy,
    journal_path: PathBuf,
    /// Opened once its state exists, so watching never creates it.
    journal: Option<OrderJournal>,
}

impl Followed {
    async fn journal(&mut self) -> Option<&OrderJournal> {
        if self.journal.is_none() {
            let db_path = StateDatabase::new(self.journal_path.clone())
                .path()
                .to_path_buf();
            if tokio::fs::try_exists(db_path).await.unwrap_or(false) {
                self.journal = Some(OrderJournal::new(self.journal_path.clone()));
            }
        }
        self.journal.as_ref()
    }
    /// The journal, created if need be, for a command.
    fn journal_for_command(&mut self) -> &OrderJournal {
        self.journal
            .get_or_insert_with(|| OrderJournal::new(self.journal_path.clone()))
    }
}

/// Whether `digest` is a lowercase 64-character ASCII hex SHA-256 string.
fn is_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether the command should jump ahead of queued commands and refreshes.
fn is_urgent(command: &Command) -> bool {
    matches!(command, Command::Halt { .. } | Command::Kill { .. })
}

/// Log the live client in, once; a failure is retried after a minute.
async fn ensure_login_shared(
    backend: &Backend,
    live_login: &tokio::sync::Mutex<Result<bool, Instant>>,
) -> bool {
    let Backend::Live(client) = backend else {
        return true;
    };
    let mut state = live_login.lock().await;
    match *state {
        Ok(true) => true,
        Err(at) if at.elapsed() < std::time::Duration::from_secs(60) => false,
        _ => match client.init().await {
            Ok(()) => {
                *state = Ok(true);
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "the console could not log in to Schwab");
                *state = Err(Instant::now());
                false
            }
        },
    }
}

async fn fetch_quotes(
    backend: &Backend,
    live_login: &tokio::sync::Mutex<Result<bool, Instant>>,
    live_quotes: bool,
    symbols: Vec<String>,
) -> Result<Vec<QuoteView>, String> {
    if symbols.is_empty() {
        return Ok(Vec::new());
    }
    if matches!(backend, Backend::Live(_))
        && (!live_quotes || !ensure_login_shared(backend, live_login).await)
    {
        return Ok(Vec::new());
    }
    let refs: Vec<&str> = symbols.iter().map(String::as_str).collect();
    let quotes = backend
        .quotes(&refs, &[], None)
        .await
        .map_err(|e| format!("quotes: {}", e.message))?;
    let quotes = serde_json::to_value(quotes).map_err(|e| e.to_string())?;
    Ok(refs
        .iter()
        .filter_map(|symbol| crate::read::quote(symbol, &quotes))
        .collect())
}

async fn cancel_working_orders_all(
    backend: &Backend,
    live_login: &tokio::sync::Mutex<Result<bool, Instant>>,
    accounts: Vec<String>,
) -> anyhow::Result<String> {
    anyhow::ensure!(
        ensure_login_shared(backend, live_login).await,
        "Trading is halted, but the console could not log in to Schwab to cancel \
         orders; run `rustyschwab-admin kill`"
    );
    let (mut cancelled, mut failed) = (0, 0);
    for account in &accounts {
        match backend.trading().cancel_working_orders(account).await {
            Ok(outcomes) => {
                for (_, outcome) in outcomes {
                    if outcome.is_ok() {
                        cancelled += 1;
                    } else {
                        failed += 1;
                    }
                }
            }
            Err(e) => {
                failed += 1;
                tracing::warn!(account, error = %e, "kill could not list working orders");
            }
        }
    }
    Ok(format!(
        "Halted; {cancelled} orders cancelled{}",
        if failed > 0 {
            format!(", {failed} failed (see the log)")
        } else {
            String::new()
        }
    ))
}

async fn cancel_single_order(
    backend: &Backend,
    live_login: &tokio::sync::Mutex<Result<bool, Instant>>,
    account: &str,
    order_id: &str,
) -> anyhow::Result<String> {
    anyhow::ensure!(
        ensure_login_shared(backend, live_login).await,
        "The console could not log in to Schwab to cancel the order"
    );
    backend.trading().cancel_order(account, order_id).await?;
    Ok(format!("Canceled order {order_id}"))
}

async fn read_config_async(path: PathBuf) -> anyhow::Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || rustyschwab_mcp::read_config(&path)).await?
}

/// The console: what a frontend reads from and commands through.
pub struct Console {
    config: ConsoleConfig,
    backend: Backend,
    /// When watching a paper venue read-only, the config needed to open it
    /// read-write lazily on the first mutating venue command.
    paper_writable: Option<(PathBuf, rustyschwab::paper::PaperConfig)>,
    /// The venue's own journal (orders, account baselines, the halt).
    state: StateDatabase,
    followed: Vec<Followed>,
    cursors: HashMap<String, i64>,
    activity: VecDeque<ActivityView>,
    quotes: Vec<QuoteView>,
    quoted_at: Option<Instant>,
    /// Whether the live client has logged in (for quotes and kill); the
    /// time of the last failed attempt, so it is not retried every tick.
    live_login: Arc<tokio::sync::Mutex<Result<bool, Instant>>>,
    quote_warning: Option<String>,
}

impl std::fmt::Debug for Console {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Console")
            .field("mode", &self.mode())
            .field("operator", &self.config.operator)
            .field(
                "principals",
                &self
                    .followed
                    .iter()
                    .map(|p| &p.policy.name)
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl Console {
    /// Open the venue and the principals' journals `config` names. Nothing
    /// is sent to Schwab.
    pub async fn open(config: ConsoleConfig) -> anyhow::Result<Self> {
        let (backend, state, paper_writable) = match &config.paper {
            Some(files) => {
                let bytes = read_config_async(files.config.clone()).await?;
                let paper: rustyschwab::paper::PaperConfig = serde_json::from_slice(&bytes)?;
                let broker = Arc::new(
                    PaperBroker::open_read_only(paper.clone(), files.state.clone()).await?,
                );
                let state = broker.order_journal().database().clone();
                (
                    Backend::Paper(Paper {
                        broker,
                        market_data: None,
                    }),
                    state,
                    Some((files.state.clone(), paper)),
                )
            }
            None => {
                let client = SchwabClient::new(SchwabConfig::from_env()?)?;
                let state = client.order_journal().database().clone();
                (Backend::Live(Arc::new(client)), state, None)
            }
        };
        let policies: Vec<PrincipalPolicy> = match &config.policy_file {
            Some(path) => {
                let bytes = read_config_async(path.clone()).await?;
                serde_json::from_slice(&bytes)?
            }
            None => Vec::new(),
        };
        let mut followed = Vec::new();
        for policy in policies {
            policy.validate()?;
            anyhow::ensure!(
                policy.name != config.operator,
                "The operator ({}) must not share a principal's name",
                config.operator
            );
            let digest = rustyschwab_mcp::policy::digest(policy.name.as_bytes());
            let journal_path = backend.trading().principal_journal_path(&digest);
            followed.push(Followed {
                policy,
                journal_path,
                journal: None,
            });
        }
        Ok(Self {
            config,
            backend,
            paper_writable,
            state,
            followed,
            cursors: HashMap::new(),
            activity: VecDeque::new(),
            quotes: Vec::new(),
            quoted_at: None,
            live_login: Arc::new(tokio::sync::Mutex::new(Ok(false))),
            quote_warning: None,
        })
    }

    /// The venue: `live` or `paper`.
    pub fn mode(&self) -> &'static str {
        self.backend.mode()
    }

    pub fn operator(&self) -> &str {
        &self.config.operator
    }

    /// Read everything again, including quotes.
    pub async fn refresh(&mut self) -> Snapshot {
        let mut snapshot = self.refresh_local().await;
        if let Err(e) = self.refresh_quotes(&snapshot).await {
            self.quote_warning = Some(e.clone());
            snapshot.warnings.push(e);
        } else {
            self.quote_warning = None;
        }
        snapshot.quotes = self.quotes.clone();
        snapshot
    }

    /// Read local state (SQLite journals and heartbeat metadata) without
    /// touching live HTTP.
    async fn refresh_local(&mut self) -> Snapshot {
        let now = Timestamp::now();
        let mut snapshot = Snapshot::empty(self.mode(), &self.config.operator);
        snapshot.at = now;
        let store = self.backend.trading().execution_store();
        match store.operator_halt().await {
            Ok(halt) => snapshot.halt = halt,
            Err(e) => snapshot.warnings.push(format!("operator halt: {e}")),
        }
        let mut placed: HashMap<(String, String), String> = HashMap::new();
        let mut fresh = Vec::new();
        for index in 0..self.followed.len() {
            let view = self
                .principal(index, now, &mut snapshot, &mut placed, &mut fresh)
                .await;
            snapshot.principals.push(view);
        }
        self.activity.extend(fresh);
        self.activity
            .make_contiguous()
            .sort_by(|a, b| a.at.cmp(&b.at).then(a.sequence.cmp(&b.sequence)));
        while self.activity.len() > ACTIVITY_SHOWN {
            self.activity.pop_front();
        }
        snapshot.activity = self.activity.iter().cloned().collect();
        snapshot.approvals.sort_by_key(|a| a.first_seen);

        let accounts = self.accounts(&mut snapshot.warnings).await;
        for hash in &accounts {
            self.account(hash, now, &placed, &mut snapshot).await;
        }
        if let Some(warning) = &self.quote_warning {
            snapshot.warnings.push(warning.clone());
        }
        snapshot.quotes = self.quotes.clone();
        snapshot
    }

    async fn principal(
        &mut self,
        index: usize,
        now: Timestamp,
        snapshot: &mut Snapshot,
        placed: &mut HashMap<(String, String), String>,
        fresh: &mut Vec<ActivityView>,
    ) -> PrincipalView {
        let now_ms = now.as_millisecond();
        let followed = &mut self.followed[index];
        let policy = followed.policy.clone();
        let name = policy.name.clone();
        let mut view = PrincipalView {
            name: name.clone(),
            approval: policy.approval_mode(),
            delegation: None,
            ceiling: policy.delegation_ceiling(),
            dead_man: None,
            budget: BudgetView {
                max_orders: policy.max_daily_orders.map(|v| v.get()),
                max_notional: policy.max_daily_notional,
                ..BudgetView::default()
            },
            pending_submissions: 0,
            last_call: None,
            active: false,
        };
        let Some(journal) = followed.journal().await.cloned() else {
            return view;
        };
        view.active = true;
        let mut warn = |what: &str, e: &dyn std::fmt::Display| {
            snapshot.warnings.push(format!("{name}: {what}: {e}"));
        };
        match delegation::stored(&journal).await {
            Ok(grant) => {
                view.approval = delegation::effective(&policy, grant.as_ref(), now_ms);
                view.delegation = grant.filter(|g| g.active(now_ms) && g.mode == view.approval);
            }
            Err(e) => warn("delegation", &e),
        }
        let heartbeat = rustyschwab_mcp::dead_man::heartbeat_path(&journal);
        let heard = tokio::fs::metadata(&heartbeat)
            .await
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| Timestamp::try_from(t).ok());
        view.last_call = heard;
        if let Some(window) = policy.dead_man_secs {
            let window = u64::from(window.get());
            let silent = heard.map_or(window, |at| now.duration_since(at).as_secs().max(0) as u64);
            view.dead_man = Some(DeadManView {
                window_secs: window,
                seconds_left: window.saturating_sub(silent),
            });
        }
        match rustyschwab_mcp::guardrails::day_usage(&journal, &policy, None).await {
            Ok(usage) => {
                view.budget.orders_used = usage.orders;
                view.budget.notional_used = usage.notional;
            }
            Err(e) => warn("daily budget", &e),
        }
        match journal.unresolved_records(&name).await {
            Ok(records) => view.pending_submissions = records.len(),
            Err(e) => warn("pending submissions", &e),
        }
        use std::collections::hash_map::Entry;
        match self.cursors.entry(name.clone()) {
            Entry::Vacant(slot) => match journal.recent_activity(ACTIVITY_SHOWN as u32).await {
                Ok(page) => {
                    let tail = page.last().map_or(0, |e| e.sequence);
                    slot.insert(tail);
                    fresh.extend(page.into_iter().map(|entry| activity(&name, entry)));
                }
                Err(e) => warn("activity", &e),
            },
            Entry::Occupied(mut slot) => {
                let cursor = *slot.get();
                match journal.activity_page(cursor, 500).await {
                    Ok(page) if page.is_empty() && cursor > 0 => {
                        // Detect a truncated or recreated journal whose highest
                        // sequence is now below our saved cursor.
                        match journal.recent_activity(ACTIVITY_SHOWN as u32).await {
                            Ok(recent) => {
                                let head_seq = recent.last().map_or(0, |e| e.sequence);
                                if head_seq < cursor {
                                    slot.insert(head_seq);
                                    self.activity.retain(|a| a.principal != name);
                                    fresh.retain(|a| a.principal != name);
                                    fresh.extend(
                                        recent.into_iter().map(|entry| activity(&name, entry)),
                                    );
                                }
                            }
                            Err(e) => warn("activity", &e),
                        }
                    }
                    Ok(page) => {
                        let regressed = page.iter().any(|e| e.sequence <= cursor);
                        if regressed {
                            self.activity.retain(|a| a.principal != name);
                            fresh.retain(|a| a.principal != name);
                            match journal.recent_activity(ACTIVITY_SHOWN as u32).await {
                                Ok(recent) => {
                                    let tail = recent.last().map_or(0, |e| e.sequence);
                                    slot.insert(tail);
                                    fresh.extend(
                                        recent.into_iter().map(|entry| activity(&name, entry)),
                                    );
                                }
                                Err(e) => warn("activity", &e),
                            }
                        } else {
                            for entry in page {
                                *slot.get_mut() = entry.sequence;
                                fresh.push(activity(&name, entry));
                            }
                        }
                    }
                    Err(e) => warn("activity", &e),
                }
            }
        }
        let since = now_ms - 24 * 3_600_000;
        match journal.intents(None, since, 200).await {
            Ok(intents) => snapshot.approvals.extend(
                intents
                    .into_iter()
                    .filter(|i| i.principal == name && i.state == IntentState::Awaiting)
                    .map(|i| ApprovalView {
                        description: rustyschwab_mcp::approvals::describe(&i.tool, &i.arguments),
                        rationale: i.arguments["rationale"].as_str().map(str::to_owned),
                        principal: i.principal,
                        digest: i.digest,
                        tool: i.tool,
                        first_seen: Timestamp::from_millisecond(i.first_seen).unwrap_or(now),
                        seen: i.seen,
                    }),
            ),
            Err(e) => warn("approvals", &e),
        }
        // Which orders are this principal's: the id its dispatch recorded,
        // or the tag it sent.
        match journal.records_since(&name, now_ms - 7 * 86_400_000).await {
            Ok(records) => {
                for record in records {
                    let arguments = &record.request["arguments"];
                    let Some(account) = arguments["account_hash"].as_str() else {
                        continue;
                    };
                    let id = match &record.outcome {
                        Some(SubmissionOutcome::Accepted { order_id }) => order_id.clone(),
                        Some(SubmissionOutcome::Reconciled { evidence }) => {
                            match rustyschwab_mcp::journal::Dispatch::parse(evidence) {
                                Some(rustyschwab_mcp::journal::Dispatch::Completed {
                                    order_id,
                                }) => order_id,
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    let key = id.or_else(|| {
                        let tag = arguments["order"]["tag"]
                            .as_str()
                            .map(str::to_owned)
                            .or_else(|| {
                                record.request["intentDigest"]
                                    .as_str()
                                    .map(rustyschwab_mcp::policy::intent_tag)
                            })?;
                        Some(format!("tag:{tag}"))
                    });
                    if let Some(key) = key {
                        placed.insert((account.to_owned(), key), name.clone());
                    }
                }
            }
            Err(e) => warn("orders placed", &e),
        }
        view
    }

    /// The accounts to show: the venue's, and those a principal is granted.
    async fn accounts(&self, warnings: &mut Vec<String>) -> Vec<String> {
        let mut accounts = BTreeSet::new();
        match &self.backend {
            Backend::Paper(_) => match self.backend.account_numbers().await {
                Ok(numbers) => accounts.extend(numbers.into_iter().map(|a| a.hash_value)),
                Err(e) => warnings.push(format!("accounts: {}", e.message)),
            },
            Backend::Live(_) => match self.state.known_accounts().await {
                Ok(known) => accounts.extend(known),
                Err(e) => warnings.push(format!("accounts: {e}")),
            },
        }
        for followed in &self.followed {
            accounts.extend(followed.policy.accounts.iter().cloned());
        }
        accounts.into_iter().collect()
    }

    async fn account(
        &self,
        hash: &str,
        now: Timestamp,
        placed: &HashMap<(String, String), String>,
        snapshot: &mut Snapshot,
    ) {
        let (account, observed_at, orders) = match &self.backend {
            Backend::Paper(_) => {
                let venue_now = self.backend.now().await.unwrap_or(now);
                let account = self
                    .backend
                    .account(hash, true)
                    .await
                    .map_err(|e| e.message)
                    .and_then(|a| serde_json::to_value(a).map_err(|e| e.to_string()));
                let params = OrdersParams::new(
                    venue_now
                        - SignedDuration::from_hours(
                            rustyschwab_mcp::portfolio::ORDER_LOOKBACK_DAYS * 24,
                        ),
                    venue_now,
                );
                let orders = self
                    .backend
                    .account_orders(hash, &params)
                    .await
                    .map_err(|e| e.message)
                    .map(|orders| {
                        orders
                            .into_iter()
                            .filter_map(|o| serde_json::to_value(o).ok())
                            .collect::<Vec<_>>()
                    });
                (account, Some(venue_now), orders)
            }
            Backend::Live(_) => {
                let state = self.state.account_state(hash).await;
                let observed = state
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .and_then(|s| Timestamp::from_millisecond(s.observed_at).ok());
                let account = match state {
                    Ok(Some(state)) => Ok(state.snapshot),
                    Ok(None) => Err("not reconciled yet".to_owned()),
                    Err(e) => Err(e.to_string()),
                };
                let orders = self
                    .state
                    .known_orders(hash, 200)
                    .await
                    .map_err(|e| e.to_string());
                (account, observed, orders)
            }
        };
        match account {
            Ok(account) => {
                let mut view = crate::read::account(hash, &account);
                view.observed_at = observed_at;
                snapshot.accounts.push(view);
            }
            Err(e) => snapshot.warnings.push(format!("account {hash}: {e}")),
        }
        match orders {
            Ok(orders) => {
                let mut views = Vec::new();
                for order in &orders {
                    crate::read::orders(hash, order, &mut views);
                }
                for view in &mut views {
                    view.principal = placed
                        .get(&(hash.to_owned(), view.order_id.clone()))
                        .cloned();
                }
                // Tags are on the payload, so match them separately.
                for order in &orders {
                    if let Some(tag) = order["tag"].as_str()
                        && let Some(principal) =
                            placed.get(&(hash.to_owned(), format!("tag:{tag}")))
                        && let Some(id) = order["orderId"]
                            .as_i64()
                            .map(|i| i.to_string())
                            .or_else(|| order["orderId"].as_str().map(str::to_owned))
                        && let Some(view) = views.iter_mut().find(|v| v.order_id == id)
                    {
                        view.principal.get_or_insert_with(|| principal.clone());
                    }
                }
                views.sort_by(|a, b| b.working.cmp(&a.working).then(b.entered.cmp(&a.entered)));
                let working = views.iter().filter(|v| v.working).count();
                views.truncate(working + RECENT_ORDERS);
                snapshot.orders.extend(views);
            }
            Err(e) => snapshot.warnings.push(format!("orders {hash}: {e}")),
        }
    }

    fn quote_symbols(&self, snapshot: &Snapshot) -> Vec<String> {
        let mut symbols: BTreeSet<String> = self.config.watchlist.iter().cloned().collect();
        for account in &snapshot.accounts {
            symbols.extend(account.positions.iter().map(|p| p.symbol.clone()));
        }
        for order in snapshot.orders.iter().filter(|o| o.working) {
            symbols.extend(order.leg_symbols.iter().cloned());
        }
        symbols.into_iter().take(MAX_QUOTED).collect()
    }

    async fn refresh_quotes(&mut self, snapshot: &Snapshot) -> Result<(), String> {
        if self
            .quoted_at
            .is_some_and(|at| at.elapsed() < self.config.quote_refresh)
        {
            return Ok(());
        }
        self.quoted_at = Some(Instant::now());
        let symbols = self.quote_symbols(snapshot);
        self.quotes = fetch_quotes(
            &self.backend,
            &self.live_login,
            self.config.live_quotes,
            symbols,
        )
        .await?;
        Ok(())
    }

    /// Upgrade a read-only paper venue handle to read-write on the first
    /// mutating operator command (`Halt`, `Resume`, `Kill`, `CancelOrder`).
    async fn ensure_writable_backend(&mut self) -> anyhow::Result<Backend> {
        if let Some((path, config)) = self.paper_writable.clone() {
            let broker = Arc::new(PaperBroker::open(path, config).await?);
            let state = broker.order_journal().database().clone();
            let backend = Backend::Paper(Paper {
                broker,
                market_data: None,
            });
            self.backend = backend.clone();
            self.state = state;
            self.paper_writable = None;
            return Ok(backend);
        }
        Ok(self.backend.clone())
    }

    fn followed(&mut self, principal: &str) -> anyhow::Result<&mut Followed> {
        self.followed
            .iter_mut()
            .find(|f| f.policy.name == principal)
            .ok_or_else(|| anyhow::anyhow!("No principal named {principal} in the policy file"))
    }

    /// Carry out `command`; the answer says what was done.
    pub async fn execute(&mut self, command: Command) -> anyhow::Result<String> {
        let operator = self.config.operator.clone();
        match command {
            Command::Approve { principal, digest } => {
                let journal = self.followed(&principal)?.journal_for_command().clone();
                let intent = journal
                    .intents(Some(&digest), 0, 1)
                    .await?
                    .pop()
                    .ok_or_else(|| anyhow::anyhow!("{principal} has not asked for {digest}"))?;
                anyhow::ensure!(
                    intent.principal == principal,
                    "That order was asked for by {}, not {principal}",
                    intent.principal
                );
                anyhow::ensure!(
                    intent.state == IntentState::Awaiting,
                    "That order is no longer waiting ({:?})",
                    intent.state
                );
                let expires = Timestamp::now().as_second() + APPROVAL_MINUTES * 60;
                journal
                    .approve(&principal, &digest, &operator, expires)
                    .await?;
                Ok(format!(
                    "Approved for {APPROVAL_MINUTES} minutes: {}",
                    rustyschwab_mcp::approvals::describe(&intent.tool, &intent.arguments)
                ))
            }
            Command::Deny { principal, digest } => {
                anyhow::ensure!(
                    is_sha256_hex(&digest),
                    "Digest must be 64 lowercase hex characters"
                );
                let journal = self.followed(&principal)?.journal_for_command().clone();
                let intent = journal
                    .intents(Some(&digest), 0, 1)
                    .await?
                    .pop()
                    .ok_or_else(|| anyhow::anyhow!("{principal} has not asked for {digest}"))?;
                anyhow::ensure!(
                    intent.principal == principal,
                    "That order was asked for by {}, not {principal}",
                    intent.principal
                );
                journal.revoke_approval(&digest, &operator).await?;
                let short: String = digest.chars().take(12).collect();
                Ok(format!("Refused {principal}'s order {short}"))
            }
            Command::Delegate {
                principal,
                mode,
                until,
            } => {
                let followed = self.followed(&principal)?;
                let policy = followed.policy.clone();
                let journal = followed.journal_for_command().clone();
                let grant = delegation::grant(
                    &journal,
                    &policy,
                    mode,
                    until.map(|u| u.as_millisecond()),
                    &operator,
                )
                .await?;
                Ok(format!(
                    "{principal}: {} {}",
                    describe_mode(&grant.mode),
                    match until {
                        Some(until) => format!("until {}", until.strftime("%Y-%m-%d %H:%M UTC")),
                        None => "until cancelled".into(),
                    }
                ))
            }
            Command::EndDelegation { principal } => {
                let followed = self.followed(&principal)?;
                let own = describe_mode(&followed.policy.approval_mode());
                let journal = followed.journal_for_command().clone();
                delegation::cancel(&journal, &operator).await?;
                Ok(format!("{principal}: back to its policy ({own})"))
            }
            Command::Halt { reason } => {
                anyhow::ensure!(!reason.trim().is_empty(), "A halt needs a reason");
                let backend = self.ensure_writable_backend().await?;
                backend
                    .trading()
                    .execution_store()
                    .set_operator_halt(Some(reason.clone()), &operator)
                    .await?;
                Ok(format!("Trading halted: {reason}"))
            }
            Command::Resume => {
                let backend = self.ensure_writable_backend().await?;
                backend
                    .trading()
                    .execution_store()
                    .set_operator_halt(None, &operator)
                    .await?;
                Ok("Trading resumed".into())
            }
            Command::Kill { reason } => {
                anyhow::ensure!(!reason.trim().is_empty(), "A kill needs a reason");
                let backend = self.ensure_writable_backend().await?;
                // Halt first, so nothing new is placed while orders are cancelled.
                backend
                    .trading()
                    .halt_submissions(&reason, &operator)
                    .await?;
                let mut warnings = Vec::new();
                let accounts = self.accounts(&mut warnings).await;
                cancel_working_orders_all(&backend, &self.live_login, accounts).await
            }
            Command::CancelOrder { account, order_id } => {
                let backend = self.ensure_writable_backend().await?;
                cancel_single_order(&backend, &self.live_login, &account, &order_id).await
            }
        }
    }

    /// Run the console on its own task: it refreshes local state every
    /// `config.refresh`, and at once after a command. Slow live HTTP calls
    /// (quotes, order cancellations, login) run on separate tasks so urgent
    /// `Halt` / `Kill` commands never wait on Schwab REST.
    pub fn spawn(mut self) -> Handle {
        let (snapshots, receiver) = watch::channel(Arc::new(Snapshot::empty(
            self.mode(),
            &self.config.operator,
        )));
        let (urgent, mut urgent_requests) = mpsc::channel::<Request>(16);
        let (commands, mut requests) = mpsc::channel::<Request>(16);
        let (quote_tx, mut quote_rx) = mpsc::channel::<Result<Vec<QuoteView>, String>>(4);
        let period = self.config.refresh;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(period);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut quote_in_flight = false;
            loop {
                let mut publish = true;
                tokio::select! {
                    biased;
                    request = urgent_requests.recv() => {
                        let Some(Request { command, reply }) = request else { return };
                        match command {
                            Command::Kill { reason } => {
                                if reason.trim().is_empty() {
                                    let _ = reply.send(Err("A kill needs a reason".into()));
                                } else {
                                    let operator = self.config.operator.clone();
                                    match self.ensure_writable_backend().await {
                                        Ok(backend) => {
                                            match backend
                                                .trading()
                                                .halt_submissions(&reason, &operator)
                                                .await
                                            {
                                                Ok(_) => {
                                                    let mut warnings = Vec::new();
                                                    let accounts =
                                                        self.accounts(&mut warnings).await;
                                                    let live_login = Arc::clone(&self.live_login);
                                                    tokio::spawn(async move {
                                                        let outcome = cancel_working_orders_all(
                                                            &backend,
                                                            &live_login,
                                                            accounts,
                                                        )
                                                        .await
                                                        .map_err(|e| format!("{e:#}"));
                                                        let _ = reply.send(outcome);
                                                    });
                                                }
                                                Err(e) => {
                                                    let _ = reply.send(Err(format!("{e:#}")));
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            let _ = reply.send(Err(format!("{e:#}")));
                                        }
                                    }
                                }
                            }
                            other => {
                                let outcome = self.execute(other).await.map_err(|e| format!("{e:#}"));
                                let _ = reply.send(outcome);
                            }
                        }
                    }
                    request = requests.recv() => {
                        let Some(Request { command, reply }) = request else { return };
                        match command {
                            Command::CancelOrder { account, order_id } => {
                                match self.ensure_writable_backend().await {
                                    Ok(backend) => {
                                        let live_login = Arc::clone(&self.live_login);
                                        tokio::spawn(async move {
                                            let outcome = cancel_single_order(
                                                &backend,
                                                &live_login,
                                                &account,
                                                &order_id,
                                            )
                                            .await
                                            .map_err(|e| format!("{e:#}"));
                                            let _ = reply.send(outcome);
                                        });
                                        publish = false;
                                    }
                                    Err(e) => {
                                        let _ = reply.send(Err(format!("{e:#}")));
                                    }
                                }
                            }
                            other => {
                                let outcome = self.execute(other).await.map_err(|e| format!("{e:#}"));
                                let _ = reply.send(outcome);
                            }
                        }
                    }
                    Some(result) = quote_rx.recv() => {
                        quote_in_flight = false;
                        match result {
                            Ok(quotes) => {
                                self.quotes = quotes;
                                self.quote_warning = None;
                            }
                            Err(err) => {
                                self.quote_warning = Some(err);
                            }
                        }
                    }
                    _ = tick.tick() => {}
                }
                if !publish {
                    continue;
                }
                let snapshot = self.refresh_local().await;
                if !quote_in_flight
                    && self
                        .quoted_at
                        .is_none_or(|at| at.elapsed() >= self.config.quote_refresh)
                {
                    self.quoted_at = Some(Instant::now());
                    let symbols = self.quote_symbols(&snapshot);
                    if symbols.is_empty()
                        || (matches!(self.backend, Backend::Live(_)) && !self.config.live_quotes)
                    {
                        self.quotes.clear();
                        self.quote_warning = None;
                    } else {
                        quote_in_flight = true;
                        let backend = self.backend.clone();
                        let live_login = Arc::clone(&self.live_login);
                        let live_quotes = self.config.live_quotes;
                        let tx = quote_tx.clone();
                        tokio::spawn(async move {
                            let res =
                                fetch_quotes(&backend, &live_login, live_quotes, symbols).await;
                            let _ = tx.send(res).await;
                        });
                    }
                }
                if snapshots.send(Arc::new(snapshot)).is_err() {
                    return;
                }
            }
        });
        Handle {
            receiver,
            urgent,
            commands,
        }
    }
}

/// A tool call from its activity entry.
fn activity(principal: &str, entry: rustyschwab::execution::Activity) -> ActivityView {
    let payload = &entry.payload;
    let tool = payload["tool"].as_str().unwrap_or("?").to_owned();
    let arguments = &payload["arguments"];
    let summary = if arguments.get("order").is_some() || tool == "cancel_order" {
        rustyschwab_mcp::approvals::describe(&tool, arguments)
    } else {
        brief(arguments)
    };
    ActivityView {
        sequence: entry.sequence,
        at: Timestamp::from_millisecond(entry.at).unwrap_or(Timestamp::UNIX_EPOCH),
        principal: principal.to_owned(),
        outcome: payload["outcome"].as_str().unwrap_or("?").to_owned(),
        duration_ms: payload["durationMs"].as_u64().unwrap_or(0),
        rationale: arguments["rationale"].as_str().map(str::to_owned),
        message: payload["message"].as_str().map(str::to_owned),
        order_id: payload["orderId"].as_str().map(str::to_owned),
        summary,
        tool,
    }
}

/// A call's arguments in a few words: their scalar values, keys first.
fn brief(arguments: &Value) -> String {
    let Some(arguments) = arguments.as_object() else {
        return String::new();
    };
    arguments
        .iter()
        .filter_map(|(key, value)| {
            let value = match value {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Array(items) if items.iter().all(Value::is_string) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
                _ => return None,
            };
            Some(format!("{key}={value}"))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A mode in words.
pub fn describe_mode(mode: &Mode) -> String {
    match mode {
        Mode::Supervised => "supervised (every order approved)".into(),
        Mode::Threshold { above } => format!("approve orders over ${above}"),
        Mode::Autonomous => "autonomous (no approvals)".into(),
    }
}

/// The notional a mode lets through unapproved, for display.
pub fn unapproved_reach(mode: &Mode) -> Option<Decimal> {
    match mode {
        Mode::Supervised => Some(Decimal::ZERO),
        Mode::Threshold { above } => Some(*above),
        Mode::Autonomous => None,
    }
}

struct Request {
    command: Command,
    reply: oneshot::Sender<Result<String, String>>,
}

/// A running console, for a frontend: the latest snapshot as it changes,
/// and commands.
#[derive(Clone)]
pub struct Handle {
    receiver: watch::Receiver<Arc<Snapshot>>,
    urgent: mpsc::Sender<Request>,
    commands: mpsc::Sender<Request>,
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handle").finish_non_exhaustive()
    }
}

impl Handle {
    /// The latest snapshot.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.receiver.borrow().clone()
    }
    /// A receiver that wakes on each new snapshot.
    pub fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.receiver.clone()
    }
    /// Carry out `command`: what was done, or why not.
    pub async fn execute(&self, command: Command) -> Result<String, String> {
        let (reply, answer) = oneshot::channel();
        let channel = if is_urgent(&command) {
            &self.urgent
        } else {
            &self.commands
        };
        channel
            .send(Request { command, reply })
            .await
            .map_err(|_| "The console has stopped".to_owned())?;
        answer
            .await
            .map_err(|_| "The console has stopped".to_owned())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_console(dir: &std::path::Path) -> (Console, PrincipalPolicy) {
        let paper_cfg = dir.join("paper.json");
        let policy_file = dir.join("policies.json");
        let policy: PrincipalPolicy = serde_json::from_value(serde_json::json!({
            "name": "desk",
            "token_sha256": "0".repeat(64),
            "tools": ["get_quote", "place_order", "cancel_order"],
            "accounts": [],
            "max_quantity": "10",
            "max_notional": "1000",
            "price_collar_bps": 500,
        }))
        .unwrap();
        let paper = serde_json::json!({
            "model_version": "equity-bbo-v2",
            "clock": "replay",
            "accounts": {
                "paper-demo": {
                    "initial_cash": "100000",
                    "limits": {
                        "max_open_quantity": "1000",
                        "max_open_notional": "50000",
                        "max_position_quantity": "2000",
                        "max_snapshot_age_ms": 5000
                    }
                }
            },
            "execution_latency_ms": 25,
            "cancel_latency_ms": 50,
            "quote_max_age_ms": 5000,
            "slippage_bps": "1",
            "market_collar_bps": "100",
            "fee_per_share": "0.005",
            "max_working_orders": 1000
        });
        std::fs::write(&paper_cfg, serde_json::to_vec(&paper).unwrap()).unwrap();
        std::fs::write(&policy_file, serde_json::to_vec(&vec![&policy]).unwrap()).unwrap();
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let state_path = state_dir.join("paper.sqlite3");
        let parsed_paper: rustyschwab::paper::PaperConfig = serde_json::from_value(paper).unwrap();
        let _seed = PaperBroker::open(state_path.clone(), parsed_paper)
            .await
            .unwrap();
        let config = ConsoleConfig {
            paper: Some(crate::config::PaperFiles {
                config: paper_cfg,
                state: state_path,
            }),
            policy_file: Some(policy_file),
            operator: "ops".into(),
            watchlist: Vec::new(),
            refresh: std::time::Duration::from_millis(200),
            quote_refresh: std::time::Duration::from_secs(60),
            live_quotes: false,
        };
        let console = Console::open(config).await.unwrap();
        (console, policy)
    }

    #[tokio::test]
    async fn deny_validates_digest_and_principal_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let (mut console, _) = test_console(dir.path()).await;

        // Invalid digests (non-hex, uppercase, short, multibyte UTF-8) are rejected.
        for bad in ["abc", &"A".repeat(64), &"g".repeat(64), &"é".repeat(32)] {
            let err = console
                .execute(Command::Deny {
                    principal: "desk".into(),
                    digest: bad.into(),
                })
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("64 lowercase hex"),
                "unexpected error for {bad:?}: {err}"
            );
        }

        // Valid format but missing intent is rejected.
        let missing = "a".repeat(64);
        let err = console
            .execute(Command::Deny {
                principal: "desk".into(),
                digest: missing,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("has not asked"), "{err}");

        // Intent belonging to another principal is rejected.
        let digest = "b".repeat(64);
        let journal = console
            .followed("desk")
            .unwrap()
            .journal_for_command()
            .clone();
        journal
            .record_intent(
                "other",
                &digest,
                "place_order",
                &serde_json::json!({"rationale": "test"}),
            )
            .await
            .unwrap();
        let err = console
            .execute(Command::Deny {
                principal: "desk".into(),
                digest: digest.clone(),
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not desk"), "{err}");

        // Matching principal succeeds.
        let own_digest = "c".repeat(64);
        journal
            .record_intent(
                "desk",
                &own_digest,
                "place_order",
                &serde_json::json!({"rationale": "test"}),
            )
            .await
            .unwrap();
        let msg = console
            .execute(Command::Deny {
                principal: "desk".into(),
                digest: own_digest,
            })
            .await
            .unwrap();
        assert!(msg.contains("cccccccccccc"), "{msg}");
    }

    #[tokio::test]
    async fn cursor_resets_when_journal_sequence_regresses() {
        let dir = tempfile::tempdir().unwrap();
        let (mut console, _) = test_console(dir.path()).await;
        let journal = console
            .followed("desk")
            .unwrap()
            .journal_for_command()
            .clone();
        for i in 0..3 {
            journal
                .record_activity(
                    "desk",
                    "tool",
                    serde_json::json!({"tool": format!("t{i}"), "outcome": "ok", "arguments": {}}),
                )
                .await
                .unwrap();
        }
        let first = console.refresh_local().await;
        assert_eq!(first.activity.len(), 3);
        assert_eq!(console.cursors.get("desk").copied(), Some(3));

        // Simulate a truncated/recreated journal with sequence starting back at 1.
        journal
            .database()
            .run(|conn| {
                conn.execute("DELETE FROM activity", [])
                    .expect("clear activity");
                conn.execute("DELETE FROM sqlite_sequence WHERE name='activity'", [])
                    .expect("reset sequence");
                Ok(())
            })
            .await
            .unwrap();
        journal
            .record_activity(
                "desk",
                "tool",
                serde_json::json!({"tool": "restarted", "outcome": "ok", "arguments": {}}),
            )
            .await
            .unwrap();
        let second = console.refresh_local().await;
        assert_eq!(second.activity.len(), 1);
        assert_eq!(second.activity[0].tool, "restarted");
        assert_eq!(console.cursors.get("desk").copied(), Some(1));
    }

    #[tokio::test]
    async fn is_sha256_hex_checks_format() {
        assert!(is_sha256_hex(&"0123456789abcdef".repeat(4)));
        assert!(!is_sha256_hex(&"0123456789ABCDEF".repeat(4)));
        assert!(!is_sha256_hex("short"));
    }
}
