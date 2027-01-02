//! The dashboard's state and what each key does. Keys never act on their
//! own: an action that changes anything goes through a confirmation and
//! comes out as a console [`Command`] for the caller to run.

use std::sync::{Arc, LazyLock};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use jiff::civil::{Weekday, time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use rust_decimal::Decimal;
use rustyschwab_console::Mode;
use rustyschwab_console::{Command, Snapshot};

/// The `America/New_York` time zone from the bundled IANA tzdb.
pub(crate) fn new_york() -> &'static TimeZone {
    static TZ: LazyLock<TimeZone> = LazyLock::new(|| {
        TimeZone::get("America/New_York").expect("bundled IANA tzdb contains America/New_York")
    });
    &TZ
}

/// The panes the selection keys move in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Tape,
    Approvals,
    Orders,
    Agents,
}

impl Pane {
    const ALL: [Pane; 4] = [Pane::Tape, Pane::Approvals, Pane::Orders, Pane::Agents];
    fn next(self, back: bool) -> Self {
        let at = Self::ALL.iter().position(|p| *p == self).unwrap_or(0);
        let len = Self::ALL.len();
        Self::ALL[if back {
            (at + len - 1) % len
        } else {
            (at + 1) % len
        }]
    }
}

/// When a delegation ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    /// Good till cancelled.
    Cancelled,
    OneHour,
    FourHours,
    /// Today's 16:00 in New York (tomorrow's, after it).
    MarketClose,
}

impl Until {
    const ALL: [Until; 4] = [
        Until::Cancelled,
        Until::OneHour,
        Until::FourHours,
        Until::MarketClose,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Until::Cancelled => "good till cancelled",
            Until::OneHour => "1 hour",
            Until::FourHours => "4 hours",
            Until::MarketClose => "today's close (16:00 ET)",
        }
    }
    pub fn at(self, now: Timestamp) -> Result<Option<Timestamp>, String> {
        match self {
            Until::Cancelled => Ok(None),
            Until::OneHour => Ok(Some(now + SignedDuration::from_hours(1))),
            Until::FourHours => Ok(Some(now + SignedDuration::from_hours(4))),
            Until::MarketClose => {
                let local = now.to_zoned_datetime(new_york().clone());
                let close = time(16, 0, 0, 0);
                let mut day = local.date();
                if local.time() >= close {
                    day = day
                        .tomorrow()
                        .map_err(|_| "Date overflow computing market close".to_owned())?;
                }
                while matches!(day.weekday(), Weekday::Saturday | Weekday::Sunday) {
                    day = day
                        .tomorrow()
                        .map_err(|_| "Date overflow skipping weekend".to_owned())?;
                }
                day.at(16, 0, 0, 0)
                    .to_zoned_datetime(new_york().clone())
                    .map(|at| Some(at.timestamp()))
                    .map_err(|_| "Could not resolve unique 16:00 ET market close time".to_owned())
            }
        }
    }
}

/// Which mode the delegation form is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeChoice {
    Supervised,
    Threshold,
    Autonomous,
}

impl ModeChoice {
    const ALL: [ModeChoice; 3] = [
        ModeChoice::Supervised,
        ModeChoice::Threshold,
        ModeChoice::Autonomous,
    ];
}

/// The delegation form for one agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateForm {
    pub principal: String,
    pub mode: ModeChoice,
    /// The threshold in dollars, as typed.
    pub amount: String,
    pub until: Until,
    /// Which row the arrow keys change: 0 mode, 1 amount, 2 until.
    pub row: usize,
    /// Inline validation error shown inside the modal without closing it.
    pub error: Option<String>,
}

impl DelegateForm {
    fn mode(&self) -> Result<Mode, String> {
        Ok(match self.mode {
            ModeChoice::Supervised => Mode::Supervised,
            ModeChoice::Autonomous => Mode::Autonomous,
            ModeChoice::Threshold => {
                let above: Decimal = self
                    .amount
                    .parse()
                    .map_err(|_| "Type a dollar amount for the threshold".to_owned())?;
                if above <= Decimal::ZERO {
                    return Err("The threshold must be positive".into());
                }
                Mode::Threshold { above }
            }
        })
    }
}

/// What the free-text prompt is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    HaltReason,
    KillReason,
}

/// A dialog over the dashboard.
#[derive(Debug, Clone, PartialEq)]
pub enum Modal {
    /// Run `command` on `y`.
    Confirm {
        title: String,
        body: String,
        command: Command,
    },
    /// Read a line of text.
    Prompt {
        purpose: Purpose,
        text: String,
    },
    /// Kill asks twice: the reason, then typing `kill`.
    KillConfirm {
        reason: String,
        typed: String,
    },
    Delegate(DelegateForm),
    Help,
}

/// The last command's result, for the status line.
#[derive(Debug, Clone)]
pub struct Status {
    pub at: Timestamp,
    pub ok: bool,
    pub text: String,
}

/// Everything the dashboard shows and remembers between frames.
#[derive(Debug)]
pub struct App {
    pub snapshot: Arc<Snapshot>,
    pub focus: Pane,
    /// Selected row in each pane; the tape lists newest first.
    pub tape: usize,
    pub approval: usize,
    pub order: usize,
    pub agent: usize,
    /// Stable IDs for the selected rows so live refreshes never shift focus
    /// onto a different item.
    tape_key: Option<(String, i64)>,
    approval_key: Option<String>,
    order_key: Option<(String, String)>,
    agent_key: Option<String>,
    pub modal: Option<Modal>,
    pub status: Option<Status>,
    /// Number of commands currently running; urgent commands bypass this.
    pub in_flight: usize,
    pub quit: bool,
}

impl App {
    pub fn new(snapshot: Arc<Snapshot>) -> Self {
        let mut app = Self {
            snapshot,
            focus: Pane::Tape,
            tape: 0,
            approval: 0,
            order: 0,
            agent: 0,
            tape_key: None,
            approval_key: None,
            order_key: None,
            agent_key: None,
            modal: None,
            status: None,
            in_flight: 0,
            quit: false,
        };
        app.capture_keys();
        app
    }

    /// Whether one or more commands are currently running.
    pub fn is_busy(&self) -> bool {
        self.in_flight > 0
    }

    /// Record that a command has been dispatched.
    pub fn begin_command(&mut self) {
        self.in_flight = self.in_flight.saturating_add(1);
    }

    fn capture_keys(&mut self) {
        self.tape_key = self
            .snapshot
            .activity
            .iter()
            .rev()
            .nth(self.tape)
            .map(|a| (a.principal.clone(), a.sequence));
        self.approval_key = self
            .snapshot
            .approvals
            .get(self.approval)
            .map(|a| a.digest.clone());
        self.order_key = self
            .snapshot
            .orders
            .get(self.order)
            .map(|o| (o.account.clone(), o.order_id.clone()));
        self.agent_key = self
            .snapshot
            .principals
            .get(self.agent)
            .map(|p| p.name.clone());
    }

    /// A new snapshot: preserve selections by stable ID where possible.
    pub fn update(&mut self, snapshot: Arc<Snapshot>) {
        self.snapshot = snapshot;
        self.tape = self
            .tape_key
            .as_ref()
            .and_then(|key| {
                self.snapshot
                    .activity
                    .iter()
                    .rev()
                    .position(|a| (&a.principal, a.sequence) == (&key.0, key.1))
            })
            .unwrap_or_else(|| {
                self.tape
                    .min(self.snapshot.activity.len().saturating_sub(1))
            });
        self.approval = self
            .approval_key
            .as_ref()
            .and_then(|key| {
                self.snapshot
                    .approvals
                    .iter()
                    .position(|a| &a.digest == key)
            })
            .unwrap_or_else(|| {
                self.approval
                    .min(self.snapshot.approvals.len().saturating_sub(1))
            });
        self.order = self
            .order_key
            .as_ref()
            .and_then(|key| {
                self.snapshot
                    .orders
                    .iter()
                    .position(|o| (&o.account, &o.order_id) == (&key.0, &key.1))
            })
            .unwrap_or_else(|| self.order.min(self.snapshot.orders.len().saturating_sub(1)));
        self.agent = self
            .agent_key
            .as_ref()
            .and_then(|key| self.snapshot.principals.iter().position(|p| &p.name == key))
            .unwrap_or_else(|| {
                self.agent
                    .min(self.snapshot.principals.len().saturating_sub(1))
            });
        self.capture_keys();
    }

    pub fn finished(&mut self, outcome: Result<String, String>) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.status = Some(match outcome {
            Ok(text) => Status {
                at: Timestamp::now(),
                ok: true,
                text,
            },
            Err(text) => Status {
                at: Timestamp::now(),
                ok: false,
                text,
            },
        });
    }

    /// Record an error status without changing `in_flight`.
    pub fn fail(&mut self, text: impl Into<String>) {
        self.status = Some(Status {
            at: Timestamp::now(),
            ok: false,
            text: text.into(),
        });
    }

    /// The agent the agent-scoped keys act on: the selected one in the
    /// agents pane, the selected approval's, order's, or tape entry's elsewhere.
    fn agent_in_focus(&self) -> Option<String> {
        let s = &self.snapshot;
        match self.focus {
            Pane::Approvals => s.approvals.get(self.approval).map(|a| a.principal.clone()),
            Pane::Tape => s
                .activity
                .iter()
                .rev()
                .nth(self.tape)
                .map(|a| a.principal.clone()),
            Pane::Orders => s.orders.get(self.order).and_then(|o| o.principal.clone()),
            Pane::Agents => s.principals.get(self.agent).map(|p| p.name.clone()),
        }
    }

    /// Handle a key; a confirmed action comes back as a command to run.
    pub fn on_key(&mut self, key: KeyEvent) -> Option<Command> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return None;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        if let Some(modal) = self.modal.take() {
            return self.on_modal_key(modal, key);
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            KeyCode::Tab => self.focus = self.focus.next(false),
            KeyCode::BackTab => self.focus = self.focus.next(true),
            KeyCode::Char('1') => self.focus = Pane::Tape,
            KeyCode::Char('2') => self.focus = Pane::Approvals,
            KeyCode::Char('3') => self.focus = Pane::Orders,
            KeyCode::Char('4') => self.focus = Pane::Agents,
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Home | KeyCode::Char('g') => self.select_first(),
            KeyCode::Char('a') => self.ask_approval(true),
            KeyCode::Char('x') => self.ask_approval(false),
            KeyCode::Char('c') => self.ask_cancel_order(),
            KeyCode::Char('d') => match self.agent_in_focus() {
                Some(principal) => {
                    let current = self
                        .snapshot
                        .principals
                        .iter()
                        .find(|p| p.name == principal)
                        .map(|p| p.approval.clone());
                    let (mode, amount) = match current {
                        Some(Mode::Threshold { above }) => {
                            (ModeChoice::Threshold, above.to_string())
                        }
                        Some(Mode::Autonomous) => (ModeChoice::Autonomous, String::new()),
                        _ => (ModeChoice::Supervised, String::new()),
                    };
                    self.modal = Some(Modal::Delegate(DelegateForm {
                        principal,
                        mode,
                        amount,
                        until: Until::Cancelled,
                        row: 0,
                        error: None,
                    }));
                }
                None => self.fail("No agent to delegate to"),
            },
            KeyCode::Char('u') => match self.agent_in_focus() {
                Some(principal) => {
                    self.modal = Some(Modal::Confirm {
                        title: "End delegation".into(),
                        body: format!("Return {principal} to its policy's own approval mode?"),
                        command: Command::EndDelegation { principal },
                    })
                }
                None => self.fail("No agent selected"),
            },
            KeyCode::Char('h') => {
                self.modal = Some(Modal::Prompt {
                    purpose: Purpose::HaltReason,
                    text: String::new(),
                })
            }
            KeyCode::Char('r') => {
                self.modal = Some(Modal::Confirm {
                    title: "Resume trading".into(),
                    body: "Clear the operator halt so agents may submit orders again?".into(),
                    command: Command::Resume,
                })
            }
            KeyCode::Char('K') => {
                self.modal = Some(Modal::Prompt {
                    purpose: Purpose::KillReason,
                    text: String::new(),
                })
            }
            _ => {}
        }
        None
    }

    fn ask_cancel_order(&mut self) {
        self.focus = Pane::Orders;
        let Some(order) = self.snapshot.orders.get(self.order).cloned() else {
            self.fail("No order selected");
            return;
        };
        if !order.working {
            self.fail(format!(
                "Order {} is not working ({})",
                order.order_id, order.status
            ));
            return;
        }
        self.modal = Some(Modal::Confirm {
            title: format!("Cancel order {}", order.order_id),
            body: format!("{} ({} {})", order.legs, order.order_type, order.status),
            command: Command::CancelOrder {
                account: order.account,
                order_id: order.order_id,
            },
        });
    }

    fn ask_approval(&mut self, approve: bool) {
        let Some(waiting) = self.snapshot.approvals.get(self.approval).cloned() else {
            self.fail("No order is waiting for approval");
            return;
        };
        self.focus = Pane::Approvals;
        let mut body = format!("{}\n{}", waiting.principal, waiting.description);
        if let Some(rationale) = &waiting.rationale {
            body.push_str(&format!("\nThe model says: {rationale}"));
        }
        self.modal = Some(Modal::Confirm {
            title: if approve {
                format!(
                    "Approve for {} minutes",
                    rustyschwab_console::APPROVAL_MINUTES
                )
            } else {
                "Refuse this order".into()
            },
            body,
            command: if approve {
                Command::Approve {
                    principal: waiting.principal,
                    digest: waiting.digest,
                }
            } else {
                Command::Deny {
                    principal: waiting.principal,
                    digest: waiting.digest,
                }
            },
        });
    }

    fn on_modal_key(&mut self, modal: Modal, key: KeyEvent) -> Option<Command> {
        match modal {
            Modal::Help => None,
            Modal::Confirm {
                title,
                body,
                command,
            } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Some(command),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => None,
                _ => {
                    self.modal = Some(Modal::Confirm {
                        title,
                        body,
                        command,
                    });
                    None
                }
            },
            Modal::Prompt { purpose, mut text } => match key.code {
                KeyCode::Esc => None,
                KeyCode::Enter if text.trim().is_empty() => {
                    self.modal = Some(Modal::Prompt { purpose, text });
                    None
                }
                KeyCode::Enter => match purpose {
                    Purpose::HaltReason => Some(Command::Halt {
                        reason: text.trim().to_owned(),
                    }),
                    Purpose::KillReason => {
                        self.modal = Some(Modal::KillConfirm {
                            reason: text.trim().to_owned(),
                            typed: String::new(),
                        });
                        None
                    }
                },
                KeyCode::Backspace => {
                    text.pop();
                    self.modal = Some(Modal::Prompt { purpose, text });
                    None
                }
                KeyCode::Char(c) if text.len() < 200 => {
                    text.push(c);
                    self.modal = Some(Modal::Prompt { purpose, text });
                    None
                }
                _ => {
                    self.modal = Some(Modal::Prompt { purpose, text });
                    None
                }
            },
            Modal::KillConfirm { reason, mut typed } => match key.code {
                KeyCode::Esc => None,
                KeyCode::Enter if typed == "kill" => Some(Command::Kill { reason }),
                KeyCode::Backspace => {
                    typed.pop();
                    self.modal = Some(Modal::KillConfirm { reason, typed });
                    None
                }
                KeyCode::Char(c) if typed.len() < 8 => {
                    typed.push(c);
                    self.modal = Some(Modal::KillConfirm { reason, typed });
                    None
                }
                _ => {
                    self.modal = Some(Modal::KillConfirm { reason, typed });
                    None
                }
            },
            Modal::Delegate(mut form) => {
                match key.code {
                    KeyCode::Esc => return None,
                    KeyCode::Enter => match form.mode().and_then(|mode| {
                        let until = form.until.at(Timestamp::now())?;
                        Ok((mode, until))
                    }) {
                        Ok((mode, until)) => {
                            return Some(Command::Delegate {
                                principal: form.principal,
                                mode,
                                until,
                            });
                        }
                        Err(e) => {
                            form.error = Some(e);
                        }
                    },
                    KeyCode::Up => form.row = form.row.saturating_sub(1),
                    KeyCode::Down | KeyCode::Tab => form.row = (form.row + 1).min(2),
                    KeyCode::Left | KeyCode::Right => {
                        let back = key.code == KeyCode::Left;
                        match form.row {
                            0 => {
                                form.mode = cycle(&ModeChoice::ALL, form.mode, back);
                                form.error = None;
                            }
                            2 => {
                                form.until = cycle(&Until::ALL, form.until, back);
                                form.error = None;
                            }
                            _ => {}
                        }
                    }
                    KeyCode::Char('s') if form.row == 0 => {
                        form.mode = ModeChoice::Supervised;
                        form.error = None;
                    }
                    KeyCode::Char('t') if form.row == 0 => {
                        form.mode = ModeChoice::Threshold;
                        form.error = None;
                    }
                    KeyCode::Char('a') if form.row == 0 => {
                        form.mode = ModeChoice::Autonomous;
                        form.error = None;
                    }
                    KeyCode::Char(c) if form.row == 1 && (c.is_ascii_digit() || c == '.') => {
                        if form.amount.len() < 12 {
                            form.amount.push(c);
                            form.error = None;
                        }
                    }
                    KeyCode::Backspace if form.row == 1 => {
                        form.amount.pop();
                        form.error = None;
                    }
                    _ => {}
                }
                self.modal = Some(Modal::Delegate(form));
                None
            }
        }
    }

    fn step(&mut self, by: isize) {
        let len = match self.focus {
            Pane::Tape => self.snapshot.activity.len(),
            Pane::Approvals => self.snapshot.approvals.len(),
            Pane::Orders => self.snapshot.orders.len(),
            Pane::Agents => self.snapshot.principals.len(),
        };
        let at = match self.focus {
            Pane::Tape => &mut self.tape,
            Pane::Approvals => &mut self.approval,
            Pane::Orders => &mut self.order,
            Pane::Agents => &mut self.agent,
        };
        *at = at.saturating_add_signed(by).min(len.saturating_sub(1));
        self.capture_keys();
    }

    fn select_first(&mut self) {
        match self.focus {
            Pane::Tape => self.tape = 0,
            Pane::Approvals => self.approval = 0,
            Pane::Orders => self.order = 0,
            Pane::Agents => self.agent = 0,
        }
        self.capture_keys();
    }
}

fn cycle<T: Copy + PartialEq>(all: &[T], current: T, back: bool) -> T {
    let at = all.iter().position(|v| *v == current).unwrap_or(0);
    let len = all.len();
    all[if back {
        (at + len - 1) % len
    } else {
        (at + 1) % len
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustyschwab_console::snapshot::ApprovalView;

    fn press(app: &mut App, code: KeyCode) -> Option<Command> {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            assert!(press(app, KeyCode::Char(c)).is_none());
        }
    }

    fn waiting() -> Arc<Snapshot> {
        let mut snapshot = Snapshot::empty("paper", "ops");
        snapshot.approvals.push(ApprovalView {
            principal: "desk".into(),
            digest: "d".repeat(64),
            tool: "place_order".into(),
            description: "BUY 1 ABC".into(),
            rationale: Some("why".into()),
            first_seen: Timestamp::now(),
            seen: 1,
        });
        Arc::new(snapshot)
    }

    #[test]
    fn approving_asks_first_and_then_names_the_order() {
        let mut app = App::new(waiting());
        assert!(press(&mut app, KeyCode::Char('a')).is_none());
        assert!(matches!(app.modal, Some(Modal::Confirm { .. })));
        let command = press(&mut app, KeyCode::Char('y')).unwrap();
        assert_eq!(
            command,
            Command::Approve {
                principal: "desk".into(),
                digest: "d".repeat(64)
            }
        );
        // Any other key leaves the question open; Esc drops it.
        press(&mut app, KeyCode::Char('x'));
        assert!(press(&mut app, KeyCode::Char('q')).is_none());
        assert!(app.modal.is_some() && !app.quit);
        press(&mut app, KeyCode::Esc);
        assert!(app.modal.is_none());
    }

    #[test]
    fn kill_needs_a_reason_and_the_word() {
        let mut app = App::new(waiting());
        press(&mut app, KeyCode::Char('K'));
        assert!(press(&mut app, KeyCode::Enter).is_none(), "no reason yet");
        type_text(&mut app, "runaway");
        assert!(press(&mut app, KeyCode::Enter).is_none());
        type_text(&mut app, "kil");
        assert!(press(&mut app, KeyCode::Enter).is_none());
        type_text(&mut app, "l");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Command::Kill {
                reason: "runaway".into()
            })
        );
    }

    #[test]
    fn the_delegation_form_builds_a_threshold_grant() {
        let mut snapshot = (*waiting()).clone();
        snapshot
            .principals
            .push(rustyschwab_console::snapshot::PrincipalView {
                name: "desk".into(),
                approval: Mode::Supervised,
                delegation: None,
                ceiling: Mode::Autonomous,
                dead_man: None,
                budget: Default::default(),
                pending_submissions: 0,
                last_call: None,
                active: true,
            });
        let mut app = App::new(Arc::new(snapshot));
        app.focus = Pane::Agents;
        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Char('t'));
        press(&mut app, KeyCode::Down);
        type_text(&mut app, "2500");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        let Some(Command::Delegate {
            principal,
            mode,
            until,
        }) = press(&mut app, KeyCode::Enter)
        else {
            panic!("no grant");
        };
        assert_eq!(principal, "desk");
        assert_eq!(
            mode,
            Mode::Threshold {
                above: Decimal::from(2500)
            }
        );
        assert!(until.is_some_and(|u| u > Timestamp::now()));
    }

    #[test]
    fn market_close_is_the_next_four_pm_in_new_york() {
        let ny = new_york().clone();
        let morning = jiff::civil::date(2026, 10, 20)
            .at(10, 0, 0, 0)
            .to_zoned_datetime(ny.clone())
            .unwrap()
            .timestamp();
        let close = Until::MarketClose
            .at(morning)
            .unwrap()
            .unwrap()
            .to_zoned_datetime(ny.clone());
        assert_eq!(
            close.strftime("%Y-%m-%d %H:%M").to_string(),
            "2026-10-20 16:00"
        );
        let evening = morning + SignedDuration::from_hours(8);
        let close = Until::MarketClose
            .at(evening)
            .unwrap()
            .unwrap()
            .to_zoned_datetime(ny.clone());
        assert_eq!(
            close.strftime("%Y-%m-%d %H:%M").to_string(),
            "2026-10-21 16:00"
        );
        // Friday after close skips Saturday and Sunday to Monday 16:00 ET.
        let friday_evening = jiff::civil::date(2026, 10, 23)
            .at(17, 0, 0, 0)
            .to_zoned_datetime(ny.clone())
            .unwrap()
            .timestamp();
        let close = Until::MarketClose
            .at(friday_evening)
            .unwrap()
            .unwrap()
            .to_zoned_datetime(ny.clone());
        assert_eq!(
            close.strftime("%Y-%m-%d %H:%M").to_string(),
            "2026-10-26 16:00"
        );
        // Saturday morning also advances to Monday 16:00 ET.
        let saturday = jiff::civil::date(2026, 10, 24)
            .at(9, 0, 0, 0)
            .to_zoned_datetime(ny.clone())
            .unwrap()
            .timestamp();
        let close = Until::MarketClose
            .at(saturday)
            .unwrap()
            .unwrap()
            .to_zoned_datetime(ny);
        assert_eq!(
            close.strftime("%Y-%m-%d %H:%M").to_string(),
            "2026-10-26 16:00"
        );
    }

    #[test]
    fn selection_tracks_stable_ids_across_updates() {
        let mut first = Snapshot::empty("paper", "ops");
        first.approvals.push(ApprovalView {
            principal: "desk".into(),
            digest: "a".repeat(64),
            tool: "place_order".into(),
            description: "BUY 1 AAA".into(),
            rationale: None,
            first_seen: Timestamp::now(),
            seen: 1,
        });
        first.approvals.push(ApprovalView {
            principal: "desk".into(),
            digest: "b".repeat(64),
            tool: "place_order".into(),
            description: "BUY 1 BBB".into(),
            rationale: None,
            first_seen: Timestamp::now(),
            seen: 1,
        });
        let mut app = App::new(Arc::new(first));
        app.focus = Pane::Approvals;
        press(&mut app, KeyCode::Down);
        assert_eq!(app.approval, 1);

        // Insert a new approval at index 0; selection must follow "bbb...".
        let mut next = (*app.snapshot).clone();
        next.approvals.insert(
            0,
            ApprovalView {
                principal: "desk".into(),
                digest: "c".repeat(64),
                tool: "place_order".into(),
                description: "BUY 1 CCC".into(),
                rationale: None,
                first_seen: Timestamp::now(),
                seen: 1,
            },
        );
        app.update(Arc::new(next));
        assert_eq!(app.approval, 2);
        assert_eq!(app.snapshot.approvals[app.approval].digest, "b".repeat(64));
    }

    #[test]
    fn delegate_modal_stays_open_with_error_on_invalid_threshold() {
        let mut snapshot = (*waiting()).clone();
        snapshot
            .principals
            .push(rustyschwab_console::snapshot::PrincipalView {
                name: "desk".into(),
                approval: Mode::Supervised,
                delegation: None,
                ceiling: Mode::Autonomous,
                dead_man: None,
                budget: Default::default(),
                pending_submissions: 0,
                last_call: None,
                active: true,
            });
        let mut app = App::new(Arc::new(snapshot));
        app.focus = Pane::Agents;
        press(&mut app, KeyCode::Char('d'));
        press(&mut app, KeyCode::Char('t'));
        assert!(press(&mut app, KeyCode::Enter).is_none());
        let Some(Modal::Delegate(form)) = &app.modal else {
            panic!("delegate modal should stay open on validation error");
        };
        assert!(form.error.is_some());
    }

    #[test]
    fn modifier_keys_are_ignored_except_ctrl_c() {
        let mut app = App::new(waiting());
        assert!(
            app.on_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT))
                .is_none()
        );
        assert!(!app.quit);
        assert!(
            app.on_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL))
                .is_none()
        );
        assert!(app.modal.is_none());
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);
    }

    #[test]
    fn agent_in_focus_uses_selected_order_principal() {
        let mut snapshot = Snapshot::empty("paper", "ops");
        snapshot
            .orders
            .push(rustyschwab_console::snapshot::OrderView {
                account: "ACC".into(),
                order_id: "100".into(),
                principal: Some("alpha".into()),
                working: true,
                status: "WORKING".into(),
                legs: "BUY 1 SPY".into(),
                leg_symbols: vec!["SPY".into()],
                order_type: "LIMIT".into(),
                price: Some(500.0),
                stop_price: None,
                quantity: Some(1.0),
                filled: Some(0.0),
                entered: None,
            });
        snapshot
            .orders
            .push(rustyschwab_console::snapshot::OrderView {
                account: "ACC".into(),
                order_id: "101".into(),
                principal: None,
                working: true,
                status: "WORKING".into(),
                legs: "BUY 1 QQQ".into(),
                leg_symbols: vec!["QQQ".into()],
                order_type: "LIMIT".into(),
                price: Some(400.0),
                stop_price: None,
                quantity: Some(1.0),
                filled: Some(0.0),
                entered: None,
            });
        let mut app = App::new(Arc::new(snapshot));
        app.focus = Pane::Orders;
        assert_eq!(app.agent_in_focus().as_deref(), Some("alpha"));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.agent_in_focus(), None);
    }

    #[test]
    fn fail_keeps_busy_and_in_flight_tracks_concurrent_commands() {
        let mut app = App::new(waiting());
        assert!(!app.is_busy());
        app.begin_command();
        assert!(app.is_busy());
        assert_eq!(app.in_flight, 1);

        // Rejecting a non-urgent command while busy must not clear busy.
        app.fail("Still running the last command");
        assert!(app.is_busy());
        assert_eq!(app.in_flight, 1);
        assert!(app.status.as_ref().is_some_and(|s| !s.ok));

        // An urgent command dispatched concurrently increments in_flight.
        app.begin_command();
        assert_eq!(app.in_flight, 2);
        app.finished(Ok("Trading halted".into()));
        assert!(app.is_busy());
        assert_eq!(app.in_flight, 1);
        app.finished(Ok("Done".into()));
        assert!(!app.is_busy());
        assert_eq!(app.in_flight, 0);

        // Extra finished() saturates cleanly at 0.
        app.finished(Err("stray".into()));
        assert_eq!(app.in_flight, 0);
    }
}
