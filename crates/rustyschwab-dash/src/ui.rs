//! Drawing the dashboard: amber on black, gains green, losses red.

use jiff::Timestamp;
use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use rustyschwab_console::Mode;

use crate::app::{App, Modal, ModeChoice, Pane, Purpose, new_york};

const AMBER: Color = Color::Rgb(255, 176, 0);
const DIM: Color = Color::Rgb(150, 105, 0);
const BLACK: Color = Color::Rgb(0, 0, 0);
const GREEN: Color = Color::Rgb(0, 210, 90);
const RED: Color = Color::Rgb(235, 60, 60);
const CYAN: Color = Color::Rgb(0, 190, 220);
const WHITE: Color = Color::Rgb(230, 230, 230);

fn amber() -> Style {
    Style::new().fg(AMBER).bg(BLACK)
}

fn signed(value: Option<f64>) -> Style {
    match value {
        Some(v) if v > 0.0 => Style::new().fg(GREEN),
        Some(v) if v < 0.0 => Style::new().fg(RED),
        _ => Style::new().fg(WHITE),
    }
}

fn money(value: Option<f64>) -> String {
    value
        .filter(|v| v.is_finite())
        .map_or_else(|| "-".into(), |v| format!("{v:.2}"))
}

/// Remove ANSI escape sequences (CSI, OSC, DCS, APC, PM), terminal control
/// characters (C0/C1, DEL), zero-width format characters, and Unicode bidi
/// override characters from untrusted text before rendering it.
fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{001B}' {
            match chars.peek().copied() {
                // Skip CSI sequence: ESC [ <params> <final byte 0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // Skip OSC/DCS/APC/PM payloads up to BEL (\x07) or ST (ESC \).
                Some(']' | 'P' | '_' | '^') => {
                    chars.next();
                    let mut saw_esc = false;
                    for next in chars.by_ref() {
                        if next == '\u{0007}' {
                            break;
                        }
                        if saw_esc && next == '\\' {
                            break;
                        }
                        saw_esc = next == '\u{001B}';
                    }
                }
                _ => {}
            }
            continue;
        }
        let code = c as u32;
        let is_ctrl = matches!(code, 0x00..=0x1F | 0x7F..=0x9F);
        let is_bidi = matches!(
            code,
            0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
        );
        let is_zero_width = matches!(code, 0x200B..=0x200D | 0x2060..=0x2064 | 0xFEFF);
        if is_bidi || is_zero_width {
            continue;
        } else if is_ctrl {
            if matches!(c, '\t' | '\n' | '\r') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A pane's frame; `key` is the digit that focuses it, if any.
fn pane(title: &str, key: Option<char>, focused: bool) -> Block<'static> {
    let style = if focused {
        Style::new()
            .fg(BLACK)
            .bg(AMBER)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(AMBER).add_modifier(Modifier::BOLD)
    };
    Block::bordered()
        .border_type(BorderType::Plain)
        .border_style(Style::new().fg(if focused { AMBER } else { DIM }))
        .title(Span::styled(
            match key {
                Some(key) => format!(" {key} {title} "),
                None => format!(" {title} "),
            },
            style,
        ))
        .style(amber())
}

fn mode_label(mode: &Mode) -> String {
    match mode {
        Mode::Supervised => "SUPERVISED".into(),
        Mode::Threshold { above } => format!("APPROVE>${above}"),
        Mode::Autonomous => "AUTONOMOUS".into(),
    }
}

fn mode_style(mode: &Mode) -> Style {
    match mode {
        Mode::Supervised => Style::new().fg(GREEN),
        Mode::Threshold { .. } => Style::new().fg(AMBER),
        Mode::Autonomous => Style::new().fg(RED).add_modifier(Modifier::BOLD),
    }
}

fn outcome_style(outcome: &str) -> Style {
    match outcome {
        "ok" => Style::new().fg(GREEN),
        "approval_required" => Style::new().fg(AMBER).add_modifier(Modifier::BOLD),
        _ => Style::new().fg(RED),
    }
}

pub fn render(frame: &mut Frame<'_>, app: &App) {
    frame.render_widget(Block::new().style(amber()), frame.area());
    let [header, agents, body, bottom, footer] = Layout::vertical([
        Constraint::Length(1),
        // Borders and the column header, then one row per agent.
        Constraint::Length(app.snapshot.principals.len().clamp(1, 6) as u16 + 3),
        Constraint::Fill(3),
        Constraint::Fill(2),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    render_header(frame, app, header);
    render_agents(frame, app, agents);
    let [tape, side] =
        Layout::horizontal([Constraint::Percentage(58), Constraint::Percentage(42)]).areas(body);
    render_tape(frame, app, tape);
    let [approvals, orders] =
        Layout::vertical([Constraint::Fill(1), Constraint::Fill(2)]).areas(side);
    render_approvals(frame, app, approvals);
    render_orders(frame, app, orders);
    let [positions, quotes, account] = Layout::horizontal([
        Constraint::Percentage(45),
        Constraint::Percentage(30),
        Constraint::Percentage(25),
    ])
    .areas(bottom);
    render_positions(frame, app, positions);
    render_quotes(frame, app, quotes);
    render_account(frame, app, account);
    render_footer(frame, app, footer);
    if let Some(modal) = &app.modal {
        render_modal(frame, app, modal);
    }
}

fn render_header(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let s = &app.snapshot;
    let clock = Timestamp::now()
        .to_zoned_datetime(new_york().clone())
        .strftime("%a %b %d %H:%M:%S ET");
    let bar = Style::new()
        .fg(BLACK)
        .bg(AMBER)
        .add_modifier(Modifier::BOLD);
    let mut spans = vec![
        Span::styled(" RUSTYSCHWAB ", bar),
        Span::styled(
            format!(" {} ", sanitize(&s.mode).to_uppercase()),
            Style::new()
                .fg(BLACK)
                .bg(if s.mode == "live" { RED } else { CYAN }),
        ),
        Span::styled(format!("  {clock}  "), Style::new().fg(WHITE)),
    ];
    match &s.halt {
        Some(reason) => spans.push(Span::styled(
            format!(" HALTED: {} ", sanitize(reason)),
            Style::new().fg(WHITE).bg(RED).add_modifier(Modifier::BOLD),
        )),
        None => spans.push(Span::styled(" TRADING ", Style::new().fg(BLACK).bg(GREEN))),
    }
    spans.push(Span::styled(
        format!("  operator {}  ", sanitize(&s.operator)),
        Style::new().fg(DIM),
    ));
    if !s.warnings.is_empty() {
        let label = if s.warnings.len() == 1 {
            format!(" 1 warning: {} ", sanitize(&s.warnings[0]))
        } else {
            format!(
                " {} warnings (+{} more): {} ",
                s.warnings.len(),
                s.warnings.len() - 1,
                sanitize(&s.warnings[0])
            )
        };
        spans.push(Span::styled(label, Style::new().fg(RED)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(amber()), area);
}

fn render_agents(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let focused = app.focus == Pane::Agents;
    let rows: Vec<Row<'_>> = app
        .snapshot
        .principals
        .iter()
        .map(|p| {
            let until = p.delegation.as_ref().map_or_else(
                || "policy".to_owned(),
                |g| {
                    let operator = sanitize(&g.operator);
                    g.until
                        .and_then(|ms| Timestamp::from_millisecond(ms).ok())
                        .map_or_else(
                            || format!("by {operator} GTC"),
                            |at| {
                                format!(
                                    "by {operator} to {}",
                                    at.to_zoned_datetime(new_york().clone()).strftime("%H:%M")
                                )
                            },
                        )
                },
            );
            let dead_man = p.dead_man.as_ref().map_or_else(
                || Cell::from("-"),
                |d| {
                    let elapsed = Timestamp::now()
                        .duration_since(app.snapshot.at)
                        .as_secs()
                        .max(0) as u64;
                    let remaining = d.seconds_left.saturating_sub(elapsed);
                    let style = if remaining < 60 {
                        Style::new().fg(RED).add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(WHITE)
                    };
                    Cell::from(Span::styled(
                        format!("{}:{:02}", remaining / 60, remaining % 60),
                        style,
                    ))
                },
            );
            let budget = format!(
                "{}/{} orders  ${}/{}",
                p.budget.orders_used,
                p.budget.max_orders.map_or("∞".into(), |m| m.to_string()),
                p.budget.notional_used.round_dp(0),
                p.budget
                    .max_notional
                    .map_or("∞".into(), |m| m.round_dp(0).to_string()),
            );
            let heard = p.last_call.map_or_else(
                || {
                    if p.active {
                        "-".into()
                    } else {
                        "never ran".into()
                    }
                },
                |at| {
                    let ago = Timestamp::now().duration_since(at).as_secs().max(0);
                    format!("{ago}s ago")
                },
            );
            Row::new(vec![
                Cell::from(Span::styled(
                    sanitize(&p.name),
                    Style::new().fg(CYAN).add_modifier(Modifier::BOLD),
                )),
                Cell::from(Span::styled(
                    mode_label(&p.approval),
                    mode_style(&p.approval),
                )),
                Cell::from(until),
                Cell::from(format!("max {}", mode_label(&p.ceiling).to_lowercase())),
                dead_man,
                Cell::from(budget),
                Cell::from(format!("{} pending", p.pending_submissions)),
                Cell::from(heard),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(14),
            Constraint::Length(16),
            Constraint::Length(20),
            Constraint::Length(18),
            Constraint::Length(7),
            Constraint::Length(28),
            Constraint::Length(10),
            Constraint::Fill(1),
        ],
    )
    .header(
        Row::new([
            "AGENT",
            "APPROVAL",
            "DELEGATED",
            "CEILING",
            "DEADMAN",
            "BUDGET TODAY",
            "",
            "LAST CALL",
        ])
        .style(Style::new().fg(DIM)),
    )
    .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
    .block(pane("AGENTS", Some('4'), focused));
    let mut state = TableState::new().with_selected(focused.then_some(app.agent));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_tape(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let focused = app.focus == Pane::Tape;
    let [list, detail] = Layout::vertical([Constraint::Fill(1), Constraint::Length(5)]).areas(area);
    let rows: Vec<Row<'_>> = app
        .snapshot
        .activity
        .iter()
        .rev()
        .map(|a| {
            Row::new(vec![
                Cell::from(
                    a.at.to_zoned_datetime(new_york().clone())
                        .strftime("%H:%M:%S")
                        .to_string(),
                ),
                Cell::from(Span::styled(sanitize(&a.principal), Style::new().fg(CYAN))),
                Cell::from(Span::styled(sanitize(&a.tool), Style::new().fg(WHITE))),
                Cell::from(Span::styled(
                    sanitize(&a.outcome),
                    outcome_style(&a.outcome),
                )),
                Cell::from(sanitize(&a.summary)),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(8),
            Constraint::Length(12),
            Constraint::Length(20),
            Constraint::Length(18),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(["TIME", "AGENT", "TOOL", "OUTCOME", "CALL"]).style(Style::new().fg(DIM)))
    .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
    .block(pane("AGENT TAPE", Some('1'), focused));
    let mut state = TableState::new()
        .with_selected((focused && !app.snapshot.activity.is_empty()).then_some(app.tape));
    frame.render_stateful_widget(table, list, &mut state);

    let selected = app.snapshot.activity.iter().rev().nth(app.tape);
    let text = match selected {
        Some(a) => {
            let mut lines = vec![Line::from(vec![
                Span::styled(
                    format!("{} {} ", sanitize(&a.principal), sanitize(&a.tool)),
                    Style::new().fg(CYAN),
                ),
                Span::styled(
                    format!("{} in {} ms", sanitize(&a.outcome), a.duration_ms),
                    outcome_style(&a.outcome),
                ),
                Span::raw(
                    a.order_id
                        .as_ref()
                        .map_or(String::new(), |id| format!("  order {}", sanitize(id))),
                ),
            ])];
            if let Some(rationale) = &a.rationale {
                lines.push(Line::from(vec![
                    Span::styled("WHY ", Style::new().fg(DIM)),
                    Span::styled(sanitize(rationale), Style::new().fg(WHITE)),
                ]));
            }
            if let Some(message) = &a.message {
                lines.push(Line::from(Span::styled(
                    sanitize(message),
                    Style::new().fg(RED),
                )));
            }
            Text::from(lines)
        }
        None => Text::from(Span::styled(
            "Waiting for the agents' first call",
            Style::new().fg(DIM),
        )),
    };
    frame.render_widget(
        Paragraph::new(text).wrap(Wrap { trim: true }).block(
            Block::bordered()
                .border_style(Style::new().fg(DIM))
                .style(amber()),
        ),
        detail,
    );
}

fn render_approvals(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let focused = app.focus == Pane::Approvals;
    let count = app.snapshot.approvals.len();
    let title = if count > 0 {
        format!("APPROVALS ({count} WAITING)")
    } else {
        "APPROVALS".into()
    };
    let rows: Vec<Row<'_>> = app
        .snapshot
        .approvals
        .iter()
        .map(|a| {
            Row::new(vec![
                Cell::from(Span::styled(sanitize(&a.principal), Style::new().fg(CYAN))),
                Cell::from(Span::styled(
                    sanitize(&a.description),
                    Style::new().fg(WHITE),
                )),
                Cell::from(a.rationale.as_deref().map(sanitize).unwrap_or_default()),
            ])
        })
        .collect();
    let block = pane(&title, Some('2'), focused);
    let block = if count > 0 {
        block.border_style(Style::new().fg(AMBER).add_modifier(Modifier::BOLD))
    } else {
        block
    };
    let table = Table::new(
        rows,
        [
            Constraint::Length(12),
            Constraint::Fill(2),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(["AGENT", "ORDER", "WHY"]).style(Style::new().fg(DIM)))
    .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
    .block(block);
    let mut state = TableState::new().with_selected((focused && count > 0).then_some(app.approval));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_orders(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let focused = app.focus == Pane::Orders;
    let rows: Vec<Row<'_>> = app
        .snapshot
        .orders
        .iter()
        .map(|o| {
            let status = if o.working {
                Style::new().fg(AMBER).add_modifier(Modifier::BOLD)
            } else if o.status == "FILLED" {
                Style::new().fg(GREEN)
            } else {
                Style::new().fg(DIM)
            };
            let price = match (
                o.order_type.as_str(),
                o.price.filter(|v| v.is_finite()),
                o.stop_price.filter(|v| v.is_finite()),
            ) {
                ("STOP_LIMIT", Some(limit), Some(stop)) => format!("{stop:.2}/{limit:.2}"),
                (_, Some(limit), Some(stop)) => format!("{stop:.2}/{limit:.2}"),
                (_, Some(limit), None) => format!("{limit:.2}"),
                (_, None, Some(stop)) => format!("STP {stop:.2}"),
                ("MARKET", None, None) => "MKT".into(),
                (_, None, None) => "-".into(),
            };
            Row::new(vec![
                Cell::from(sanitize(&o.order_id)),
                Cell::from(Span::styled(sanitize(&o.status), status)),
                Cell::from(Span::styled(sanitize(&o.legs), Style::new().fg(WHITE))),
                Cell::from(format!("{} {price}", sanitize(&o.order_type))),
                Cell::from(format!(
                    "{}/{}",
                    o.filled
                        .filter(|v| v.is_finite())
                        .map_or("-".into(), |f| f.to_string()),
                    o.quantity
                        .filter(|v| v.is_finite())
                        .map_or("-".into(), |q| q.to_string())
                )),
                Cell::from(Span::styled(
                    o.principal
                        .as_deref()
                        .map(sanitize)
                        .unwrap_or_else(|| "-".into()),
                    Style::new().fg(CYAN),
                )),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(7),
            Constraint::Length(9),
            Constraint::Fill(1),
            Constraint::Length(24),
            Constraint::Length(6),
            Constraint::Length(8),
        ],
    )
    .header(
        Row::new(["ID", "STATUS", "LEGS", "TYPE", "FILLED", "AGENT"]).style(Style::new().fg(DIM)),
    )
    .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
    .block(pane("ORDERS", Some('3'), focused));
    let mut state = TableState::new()
        .with_selected((focused && !app.snapshot.orders.is_empty()).then_some(app.order));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_positions(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let rows: Vec<Row<'_>> = app
        .snapshot
        .accounts
        .iter()
        .flat_map(|account| {
            account.positions.iter().map(move |p| {
                Row::new(vec![
                    Cell::from(sanitize(&account.number)),
                    Cell::from(Span::styled(sanitize(&p.symbol), Style::new().fg(CYAN))),
                    Cell::from(p.quantity.to_string()),
                    Cell::from(money(p.average_price)),
                    Cell::from(money(p.market_value)),
                    Cell::from(Span::styled(money(p.day_pnl), signed(p.day_pnl))),
                    Cell::from(Span::styled(money(p.open_pnl), signed(p.open_pnl))),
                ])
            })
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(7),
            Constraint::Min(10),
            Constraint::Length(7),
            Constraint::Length(9),
            Constraint::Length(10),
            Constraint::Length(9),
            Constraint::Length(9),
        ],
    )
    .header(
        Row::new([
            "ACCT", "SYMBOL", "QTY", "AVG", "VALUE", "DAY P&L", "OPEN P&L",
        ])
        .style(Style::new().fg(DIM)),
    )
    .block(pane("POSITIONS", None, false));
    frame.render_widget(table, area);
}

fn render_quotes(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let rows: Vec<Row<'_>> = app
        .snapshot
        .quotes
        .iter()
        .map(|q| {
            Row::new(vec![
                Cell::from(Span::styled(sanitize(&q.symbol), Style::new().fg(CYAN))),
                Cell::from(Span::styled(money(q.last), Style::new().fg(WHITE))),
                Cell::from(Span::styled(
                    q.change_percent
                        .filter(|p| p.is_finite())
                        .map_or("-".into(), |p| format!("{p:+.2}%")),
                    signed(q.change_percent),
                )),
                Cell::from(format!("{}x{}", money(q.bid), money(q.ask))),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Min(9),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(["SYM", "LAST", "CHG", "BID x ASK"]).style(Style::new().fg(DIM)))
    .block(pane("QUOTES", None, false));
    frame.render_widget(table, area);
}

fn render_account(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let available = area.height.saturating_sub(2) as usize;
    let per_account_full = 7;
    let compact = app.snapshot.accounts.len() > 1
        && app.snapshot.accounts.len() * per_account_full > available;
    let mut lines = Vec::new();
    for account in &app.snapshot.accounts {
        let label = |name: &str, value: Option<f64>, style: Style| {
            Line::from(vec![
                Span::styled(format!("{name:<9}"), Style::new().fg(DIM)),
                Span::styled(money(value), style),
            ])
        };
        if compact {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("ACCT {}", sanitize(&account.number)),
                    Style::new().fg(AMBER).add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(money(account.liquidation_value), Style::new().fg(WHITE)),
            ]));
            lines.push(Line::from(vec![
                Span::styled("DAY ", Style::new().fg(DIM)),
                Span::styled(money(account.day_pnl), signed(account.day_pnl)),
                Span::styled("  OPEN ", Style::new().fg(DIM)),
                Span::styled(money(account.open_pnl), signed(account.open_pnl)),
            ]));
            continue;
        }
        lines.push(Line::from(Span::styled(
            format!("ACCOUNT {}", sanitize(&account.number)),
            Style::new().fg(AMBER).add_modifier(Modifier::BOLD),
        )));
        lines.push(label(
            "VALUE",
            account.liquidation_value,
            Style::new().fg(WHITE),
        ));
        lines.push(label("CASH", account.cash, Style::new().fg(WHITE)));
        lines.push(label(
            "BUY PWR",
            account.buying_power,
            Style::new().fg(WHITE),
        ));
        lines.push(label("DAY P&L", account.day_pnl, signed(account.day_pnl)));
        lines.push(label(
            "OPEN P&L",
            account.open_pnl,
            signed(account.open_pnl),
        ));
        if let Some(at) = account.observed_at {
            let age = Timestamp::now().duration_since(at).as_secs().max(0);
            lines.push(Line::from(Span::styled(
                format!("as of {age}s ago"),
                Style::new().fg(DIM),
            )));
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "No account read yet",
            Style::new().fg(DIM),
        )));
    }
    frame.render_widget(
        Paragraph::new(lines).block(pane("ACCOUNT", None, false)),
        area,
    );
}

fn render_footer(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let key = |k: &str, label: &str| {
        vec![
            Span::styled(format!(" {k} "), Style::new().fg(BLACK).bg(AMBER)),
            Span::styled(format!(" {label} "), Style::new().fg(AMBER)),
        ]
    };
    let status_span = if app.is_busy() {
        Some(Span::styled(" working… ", Style::new().fg(AMBER)))
    } else {
        app.status.as_ref().map(|status| {
            Span::styled(
                format!(
                    " {} {} ",
                    status
                        .at
                        .to_zoned_datetime(new_york().clone())
                        .strftime("%H:%M:%S"),
                    sanitize(&status.text)
                ),
                Style::new().fg(if status.ok { GREEN } else { RED }),
            )
        })
    };
    if let Some(status) = status_span {
        let hints: Vec<Span<'_>> = [("?", "help"), ("q", "quit")]
            .iter()
            .flat_map(|(k, l)| key(k, l))
            .collect();
        let full_hints: Vec<Span<'_>> = [
            ("a", "approve"),
            ("x", "refuse"),
            ("c", "cancel"),
            ("d", "delegate"),
            ("u", "end deleg."),
            ("h", "halt"),
            ("r", "resume"),
            ("K", "kill"),
            ("?", "help"),
            ("q", "quit"),
        ]
        .iter()
        .flat_map(|(k, l)| key(k, l))
        .collect();
        let full_hints_width: usize = full_hints.iter().map(|s| s.content.chars().count()).sum();
        let status_width = status.content.chars().count();
        if (area.width as usize) >= full_hints_width + status_width {
            let mut spans = full_hints;
            spans.push(status);
            frame.render_widget(Paragraph::new(Line::from(spans)).style(amber()), area);
        } else {
            let hints_width: usize = hints.iter().map(|s| s.content.chars().count()).sum();
            let [status_area, hint_area] = Layout::horizontal([
                Constraint::Fill(1),
                Constraint::Length((hints_width as u16).min(area.width)),
            ])
            .areas(area);
            frame.render_widget(
                Paragraph::new(Line::from(status)).style(amber()),
                status_area,
            );
            frame.render_widget(Paragraph::new(Line::from(hints)).style(amber()), hint_area);
        }
        return;
    }
    let spans: Vec<Span<'_>> = [
        ("a", "approve"),
        ("x", "refuse"),
        ("c", "cancel"),
        ("d", "delegate"),
        ("u", "end deleg."),
        ("h", "halt"),
        ("r", "resume"),
        ("K", "kill"),
        ("?", "help"),
        ("q", "quit"),
    ]
    .iter()
    .flat_map(|(k, l)| key(k, l))
    .collect();
    frame.render_widget(Paragraph::new(Line::from(spans)).style(amber()), area);
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let [area] = Layout::horizontal([Constraint::Length(width.min(area.width))])
        .flex(Flex::Center)
        .areas(area);
    let [area] = Layout::vertical([Constraint::Length(height.min(area.height))])
        .flex(Flex::Center)
        .areas(area);
    area
}

fn render_modal(frame: &mut Frame<'_>, app: &App, modal: &Modal) {
    if let Modal::Confirm { title, body, .. } = modal {
        let wrap_width = frame.area().width.min(76).saturating_sub(4).max(16) as usize;
        let sanitized_lines: Vec<Line<'_>> =
            body.lines().map(|l| Line::from(sanitize(l))).collect();
        let wrapped_rows: usize = body
            .lines()
            .map(|l| sanitize(l).chars().count().max(1).div_ceil(wrap_width))
            .sum();
        let height = (wrapped_rows + 6).min(frame.area().height as usize) as u16;
        let area = centered(frame.area(), 76, height.max(6));
        let block = Block::bordered()
            .border_type(BorderType::Double)
            .border_style(Style::new().fg(AMBER))
            .title(Span::styled(
                format!(" {} ", sanitize(title)),
                Style::new()
                    .fg(BLACK)
                    .bg(AMBER)
                    .add_modifier(Modifier::BOLD),
            ))
            .style(amber());
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        let [body_area, footer_area] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(2)]).areas(inner);
        frame.render_widget(
            Paragraph::new(sanitized_lines)
                .wrap(Wrap { trim: false })
                .style(amber()),
            body_area,
        );
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled("[y] yes   [n] no", Style::new().fg(AMBER))),
            ])
            .style(amber()),
            footer_area,
        );
        return;
    }
    let (title, lines, height): (String, Vec<Line<'_>>, u16) = match modal {
        Modal::Confirm { .. } => unreachable!(),
        Modal::Prompt { purpose, text } => {
            let title = match purpose {
                Purpose::HaltReason => "Halt all trading",
                Purpose::KillReason => "KILL: halt and cancel every working order",
            };
            (
                title.into(),
                vec![
                    Line::from("Reason (recorded in the audit trail):"),
                    Line::from(Span::styled(
                        format!("> {}_", sanitize(text)),
                        Style::new().fg(WHITE),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "[Enter] continue   [Esc] cancel",
                        Style::new().fg(AMBER),
                    )),
                ],
                8,
            )
        }
        Modal::KillConfirm { reason, typed } => (
            "KILL".into(),
            vec![
                Line::from(format!("Reason: {}", sanitize(reason))),
                Line::from(Span::styled(
                    "Halts every server, then cancels every working order on every account shown.",
                    Style::new().fg(RED),
                )),
                Line::from("Type kill and press Enter to confirm:"),
                Line::from(Span::styled(
                    format!("> {}_", sanitize(typed)),
                    Style::new().fg(WHITE),
                )),
                Line::from(Span::styled("[Esc] cancel", Style::new().fg(AMBER))),
            ],
            9,
        ),
        Modal::Delegate(form) => {
            let ceiling = app
                .snapshot
                .principals
                .iter()
                .find(|p| p.name == form.principal)
                .map(|p| mode_label(&p.ceiling).to_lowercase())
                .unwrap_or_default();
            let row = |index: usize, label: &str, value: String| {
                let style = if form.row == index {
                    Style::new().fg(BLACK).bg(AMBER)
                } else {
                    Style::new().fg(WHITE)
                };
                Line::from(vec![
                    Span::styled(format!("{label:<11}"), Style::new().fg(DIM)),
                    Span::styled(format!(" {value} "), style),
                ])
            };
            let mode = match form.mode {
                ModeChoice::Supervised => "◀ supervised: approve every order ▶",
                ModeChoice::Threshold => "◀ threshold: approve orders over $ ▶",
                ModeChoice::Autonomous => "◀ autonomous: no approvals ▶",
            };
            let mut lines = vec![
                row(0, "Mode", mode.into()),
                row(
                    1,
                    "Over $",
                    if form.mode == ModeChoice::Threshold {
                        format!("{}_", sanitize(&form.amount))
                    } else {
                        "-".into()
                    },
                ),
                row(2, "Until", format!("◀ {} ▶", form.until.label())),
                Line::from(""),
                Line::from(Span::styled(
                    format!(
                        "The policy allows at most: {ceiling}. Risk limits apply in every mode."
                    ),
                    Style::new().fg(DIM),
                )),
            ];
            let mut height = 10;
            if let Some(error) = &form.error {
                lines.push(Line::from(Span::styled(
                    sanitize(error),
                    Style::new().fg(RED).add_modifier(Modifier::BOLD),
                )));
                height = 11;
            }
            lines.push(Line::from(Span::styled(
                "[↑↓] field  [←→] change  [Enter] grant  [Esc] cancel",
                Style::new().fg(AMBER),
            )));
            (
                format!("Delegate to {}", sanitize(&form.principal)),
                lines,
                height,
            )
        }
        Modal::Help => (
            "Keys".into(),
            [
                "Tab / 1-4   move between tape, approvals, orders, agents",
                "↑↓ j k      select;  g  first",
                "a / x       approve / refuse the selected waiting order",
                "c           cancel the selected working order",
                "d           delegate an approval mode to the selected agent",
                "u           end the agent's delegation (back to its policy)",
                "h / r       halt / resume all trading",
                "K           kill: halt, then cancel every working order",
                "q           quit (agents keep running)",
            ]
            .iter()
            .map(|l| Line::from(*l))
            .collect(),
            12,
        ),
    };
    let area = centered(frame.area(), 76, height);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::bordered()
                .border_type(BorderType::Double)
                .border_style(Style::new().fg(AMBER))
                .title(Span::styled(
                    format!(" {title} "),
                    Style::new()
                        .fg(BLACK)
                        .bg(AMBER)
                        .add_modifier(Modifier::BOLD),
                ))
                .style(amber()),
        ),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use rustyschwab_console::Snapshot;
    use rustyschwab_console::snapshot::{ActivityView, ApprovalView};
    use std::sync::Arc;

    fn screen(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(160, 45)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    fn screen_sized(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn sanitize_strips_control_and_bidi_chars() {
        let raw = "hello\u{001b}[31m\u{202e}world\u{0085}!\nnext";
        let cleaned = sanitize(raw);
        assert!(!cleaned.contains('\u{001b}'));
        assert!(!cleaned.contains('\u{202e}'));
        assert!(!cleaned.contains('\u{0085}'));
        assert!(cleaned.contains("helloworld!"));
        assert!(cleaned.contains("next"));
    }

    #[test]
    fn sanitize_strips_zero_width_and_osc_dcs_apc_pm_sequences() {
        let raw = concat!(
            "A",
            "\u{200B}\u{200C}\u{200D}\u{2060}\u{2064}\u{FEFF}",
            "B",
            "\u{001B}]0;evil title\u{0007}",
            "C",
            "\u{001B}]52;c;ZXZpbA==\u{001B}\\",
            "D",
            "\u{001B}P1+qpayload\u{001B}\\",
            "E",
            "\u{001B}_apc\u{0007}",
            "F",
            "\u{001B}^pm\u{001B}\\",
            "G",
            "\u{001B}]unterminated",
        );
        assert_eq!(sanitize(raw), "ABCDEFG");
    }

    #[test]
    fn render_sanitizes_agent_operator_account_position_and_quote_fields() {
        let mut snapshot = Snapshot::empty("paper", "ops");
        snapshot
            .principals
            .push(rustyschwab_console::snapshot::PrincipalView {
                name: "ag\u{001B}]0;x\u{0007}1\u{200B}".into(),
                approval: Mode::Supervised,
                delegation: Some(rustyschwab_console::Grant {
                    operator: "op\u{202E}X\u{FEFF}".into(),
                    mode: Mode::Supervised,
                    until: None,
                    granted_at: 0,
                }),
                ceiling: Mode::Supervised,
                dead_man: None,
                budget: Default::default(),
                pending_submissions: 0,
                last_call: None,
                active: true,
            });
        snapshot
            .accounts
            .push(rustyschwab_console::snapshot::AccountView {
                hash: "h".into(),
                number: "\u{200B}9999\u{001B}[31m".into(),
                liquidation_value: Some(100.0),
                cash: Some(100.0),
                buying_power: Some(100.0),
                day_pnl: Some(0.0),
                open_pnl: Some(0.0),
                positions: vec![rustyschwab_console::snapshot::PositionView {
                    symbol: "AA\u{200D}PL\u{001B}]0;p\u{0007}".into(),
                    quantity: 1.0,
                    average_price: Some(10.0),
                    market_value: Some(10.0),
                    day_pnl: Some(0.0),
                    open_pnl: Some(0.0),
                }],
                observed_at: None,
            });
        snapshot
            .quotes
            .push(rustyschwab_console::snapshot::QuoteView {
                symbol: "MS\u{2060}FT\u{001B}^pm\u{001B}\\".into(),
                last: Some(200.0),
                bid: Some(199.0),
                ask: Some(201.0),
                change: Some(1.0),
                change_percent: Some(0.5),
            });
        let text = screen(&App::new(Arc::new(snapshot)));
        assert!(text.contains("ag1"), "{text}");
        assert!(text.contains("by opX GTC"), "{text}");
        assert!(text.contains("ACCOUNT 9999"), "{text}");
        assert!(text.contains("AAPL"), "{text}");
        assert!(text.contains("MSFT"), "{text}");
        assert!(!text.contains("evil") && !text.contains('\u{200B}') && !text.contains('\u{001B}'));
    }

    #[test]
    fn money_guards_non_finite_values() {
        assert_eq!(money(Some(f64::NAN)), "-");
        assert_eq!(money(Some(f64::INFINITY)), "-");
        assert_eq!(money(Some(f64::NEG_INFINITY)), "-");
        assert_eq!(money(Some(12.3)), "12.30");
    }

    #[test]
    fn confirm_modal_pins_yes_no_even_with_long_body() {
        let mut app = App::new(Arc::new(Snapshot::empty("paper", "ops")));
        let body = (0..40)
            .map(|i| format!("line {i} with long rationale text"))
            .collect::<Vec<_>>()
            .join("\n");
        app.modal = Some(Modal::Confirm {
            title: "Approve".into(),
            body,
            command: rustyschwab_console::Command::Resume,
        });
        let text = screen_sized(&app, 80, 20);
        assert!(text.contains("[y] yes   [n] no"), "{text}");
    }

    #[test]
    fn footer_shows_error_status_on_80_col_terminal() {
        let mut app = App::new(Arc::new(Snapshot::empty("paper", "ops")));
        app.status = Some(crate::app::Status {
            at: Timestamp::now(),
            ok: false,
            text: "Boom failed".into(),
        });
        let text = screen_sized(&app, 80, 24);
        assert!(text.contains("Boom failed"), "{text}");
    }

    #[test]
    fn stop_limit_displays_both_prices_and_missing_limit_is_not_mkt() {
        let mut snapshot = Snapshot::empty("paper", "ops");
        snapshot
            .orders
            .push(rustyschwab_console::snapshot::OrderView {
                account: "A".into(),
                order_id: "1".into(),
                principal: None,
                working: true,
                status: "WORKING".into(),
                legs: "SELL 1 XYZ".into(),
                leg_symbols: vec!["XYZ".into()],
                order_type: "STOP_LIMIT".into(),
                price: Some(99.5),
                stop_price: Some(100.0),
                quantity: Some(1.0),
                filled: Some(0.0),
                entered: None,
            });
        snapshot
            .orders
            .push(rustyschwab_console::snapshot::OrderView {
                account: "A".into(),
                order_id: "2".into(),
                principal: None,
                working: true,
                status: "WORKING".into(),
                legs: "BUY 1 ABC".into(),
                leg_symbols: vec!["ABC".into()],
                order_type: "LIMIT".into(),
                price: None,
                stop_price: None,
                quantity: Some(1.0),
                filled: Some(0.0),
                entered: None,
            });
        snapshot
            .orders
            .push(rustyschwab_console::snapshot::OrderView {
                account: "A".into(),
                order_id: "3".into(),
                principal: None,
                working: true,
                status: "WORKING".into(),
                legs: "BUY 1 DEF".into(),
                leg_symbols: vec!["DEF".into()],
                order_type: "MARKET".into(),
                price: None,
                stop_price: None,
                quantity: Some(1.0),
                filled: Some(0.0),
                entered: None,
            });
        let app = App::new(Arc::new(snapshot));
        let text = screen(&app);
        assert!(text.contains("100.00/99.50"), "{text}");
        assert!(text.contains("LIMIT -"), "{text}");
        assert!(text.contains("MARKET MKT"), "{text}");
    }

    #[test]
    fn the_screen_shows_the_tape_the_queue_and_the_halt() {
        let mut snapshot = Snapshot::empty("paper", "ops");
        snapshot.halt = Some("lunch".into());
        snapshot.activity.push(ActivityView {
            sequence: 1,
            at: Timestamp::now(),
            principal: "desk".into(),
            tool: "place_order".into(),
            outcome: "approval_required".into(),
            duration_ms: 3,
            summary: "BUY 1 ABC LIMIT 9".into(),
            rationale: Some("breakout above resistance".into()),
            message: None,
            order_id: None,
        });
        snapshot.approvals.push(ApprovalView {
            principal: "desk".into(),
            digest: "d".repeat(64),
            tool: "place_order".into(),
            description: "BUY 1 ABC LIMIT 9".into(),
            rationale: None,
            first_seen: Timestamp::now(),
            seen: 1,
        });
        let mut app = App::new(Arc::new(snapshot));
        let text = screen(&app);
        assert!(text.contains("HALTED: lunch"), "{text}");
        assert!(text.contains("AGENT TAPE"));
        assert!(text.contains("approval_required"));
        assert!(text.contains("breakout above resistance"));
        assert!(text.contains("APPROVALS (1 WAITING)"));
        app.modal = Some(Modal::Help);
        assert!(screen(&app).contains("delegate an approval mode"));
    }
}
