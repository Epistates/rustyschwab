//! `rustyschwab-dash`: follow and supervise agents trading through
//! `rustyschwab-mcp`, from a terminal.
//!
//! It is a frontend over `rustyschwab-console`: it renders the console's
//! snapshots and sends it the operator's commands, nothing else.

mod app;
mod ui;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt;
use rustyschwab_console::{Console, ConsoleConfig};

/// Follow and supervise agents trading through rustyschwab-mcp. Reads the
/// same environment (and `.env`) as the server.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Who commands from this dashboard, as approvals and halts record it
    /// [default: SCHWAB_OPERATOR, else the login user].
    #[arg(long)]
    operator: Option<String>,
    /// Extra symbols to quote, comma-separated [env: SCHWAB_DASH_WATCHLIST].
    #[arg(long, value_delimiter = ',')]
    watch: Vec<String>,
    /// Append the dashboard's own log here; the terminal belongs to the UI.
    #[arg(long, default_value = "rustyschwab-dash.log")]
    log: PathBuf,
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

fn open_log_file(path: &std::path::Path) -> anyhow::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        if let Some(flags) = unix_nofollow_flags() {
            options.custom_flags(flags);
        }
    }
    let log = options
        .open(path)
        .with_context(|| format!("cannot open the log {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = log
            .metadata()
            .with_context(|| format!("cannot inspect the log {}", path.display()))?;
        anyhow::ensure!(
            metadata.file_type().is_file(),
            "log {} must be a regular file",
            path.display()
        );
        log.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("cannot restrict permissions on {}", path.display()))?;
    }
    Ok(log)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let log = open_log_file(&args.log)?;
    tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(log))
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let mut config = ConsoleConfig::from_env()?;
    if let Some(operator) = args.operator {
        let trimmed = operator.trim();
        anyhow::ensure!(!trimmed.is_empty(), "--operator must not be empty");
        config.operator = trimmed.to_owned();
    }
    config.watchlist.extend(
        args.watch
            .iter()
            .map(|s| s.trim().to_uppercase())
            .filter(|s| !s.is_empty()),
    );
    let console = Console::open(config)
        .await
        .context("could not open the state the servers keep")?;
    let handle = console.spawn();

    let terminal = ratatui::try_init().context("could not initialize terminal")?;
    let result = run(terminal, handle).await;
    ratatui::restore();
    result
}

fn is_urgent(command: &rustyschwab_console::Command) -> bool {
    matches!(
        command,
        rustyschwab_console::Command::Halt { .. } | rustyschwab_console::Command::Kill { .. }
    )
}

async fn run(
    mut terminal: ratatui::DefaultTerminal,
    handle: rustyschwab_console::Handle,
) -> anyhow::Result<()> {
    let mut app = app::App::new(handle.snapshot());
    let mut snapshots = handle.subscribe();
    let mut events = EventStream::new();
    // Clocks and countdowns move between snapshots.
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let (done, mut finished) = tokio::sync::mpsc::channel(16);
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    while !app.quit {
        terminal.draw(|frame| ui::render(frame, &app))?;
        #[cfg(unix)]
        let terminate = async {
            tokio::select! {
                _ = sigterm.recv() => {},
                _ = sighup.recv() => {},
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();
        tokio::select! {
            _ = terminate => break,
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) if key.is_press() => {
                    if let Some(command) = app.on_key(key) {
                        if !is_urgent(&command) && app.is_busy() {
                            app.fail("Still running the last command");
                            continue;
                        }
                        app.begin_command();
                        let handle = handle.clone();
                        let done = done.clone();
                        tokio::spawn(async move {
                            let _ = done.send(handle.execute(command).await).await;
                        });
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
                None => break,
            },
            changed = snapshots.changed() => {
                if changed.is_err() {
                    anyhow::bail!("the console stopped");
                }
                let snapshot: Arc<_> = snapshots.borrow_and_update().clone();
                app.update(snapshot);
            }
            Some(outcome) = finished.recv() => app.finished(outcome),
            _ = tick.tick() => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urgent_commands_are_halt_and_kill() {
        assert!(is_urgent(&rustyschwab_console::Command::Halt {
            reason: "stop".into()
        }));
        assert!(is_urgent(&rustyschwab_console::Command::Kill {
            reason: "stop".into()
        }));
        assert!(!is_urgent(&rustyschwab_console::Command::Resume));
        assert!(!is_urgent(&rustyschwab_console::Command::CancelOrder {
            account: "A".into(),
            order_id: "1".into()
        }));
    }

    #[cfg(unix)]
    #[test]
    fn open_log_file_refuses_symlinks_and_sets_0600() {
        use std::os::unix::fs::PermissionsExt;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rustyschwab-dash-log-test-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("dash.log");
        let link = dir.join("link.log");
        let file = open_log_file(&real).unwrap();
        let mode = file.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        drop(file);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(open_log_file(&link).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
