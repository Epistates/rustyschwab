//! Exercise the OAuth lifecycle against Schwab: authorize, exchange, refresh,
//! inspect and deliberately expire tokens.
//!
//! Configuration comes from the same `SCHWAB_*` variables as the SDK
//! (`SchwabConfig::from_env`, see `.env.example`), including the token store
//! kind, so this tool reads and writes tokens exactly as the SDK does.

use anyhow::Result;
use clap::{Parser, Subcommand};
use jiff::{SignedDuration, Timestamp};
use rustyschwab::auth::{AuthManager, TokenNotification, open_token_store};
use rustyschwab::client::SchwabClient;
use rustyschwab::config::SchwabConfig;
use std::sync::Arc;
use tracing::{error, info, warn};

#[derive(Parser)]
#[command(name = "auth_test")]
#[command(about = "Test Schwab OAuth authentication flow")]
struct Cli {
    /// Allow external callbacks (required for cloudflared tunnels)
    #[arg(long)]
    allow_external_callback: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start OAuth flow (prints the authorization URL)
    Authorize {
        /// Capture callback automatically with local server
        #[arg(long)]
        capture: bool,
    },
    /// Exchange authorization code for tokens (prompts on stdin when omitted)
    Exchange {
        /// Authorization code from callback. Prefer omitting this and entering
        /// it at the stdin prompt so it is not recorded in shell history or `ps`.
        code: Option<String>,
    },
    /// Refresh the access token now, whether or not it is due
    Refresh,
    /// Check token status
    Status,
    /// Quote symbols and print what Schwab calls each one
    TestApi {
        /// Symbols to quote
        #[arg(default_value = "SPY")]
        symbols: Vec<String>,
    },
    /// Mark saved tokens as expired
    SimulateExpiry {
        /// Also expire the refresh token (forces a new OAuth flow)
        #[arg(long)]
        refresh_token: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    if dotenvy::from_filename("../../.env").is_err() {
        let _ = dotenvy::dotenv();
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("rustyschwab=debug".parse()?)
                .add_directive("auth_test=debug".parse()?),
        )
        .init();

    let cli = Cli::parse();
    let mut config = SchwabConfig::from_env()?;
    config.oauth.allow_external_callback |= cli.allow_external_callback;
    config.oauth.on_token_notification = Some(Arc::new(|notification| match notification {
        TokenNotification::AccessTokenExpiring { seconds_remaining } => {
            info!("Access token expiring in {} seconds", seconds_remaining);
        }
        TokenNotification::RefreshTokenExpiring { hours_remaining } => {
            warn!(
                "Refresh token expiring in {} hours; re-authenticate soon",
                hours_remaining
            );
        }
        TokenNotification::RefreshTokenExpired => {
            error!("Refresh token has expired; a full OAuth flow is required");
        }
        TokenNotification::TokenFileCorrupted => {
            warn!("Saved tokens could not be read and need to be recreated");
        }
        TokenNotification::SessionRecreated => {
            info!("HTTP session recreated after token refresh");
        }
    }));
    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "auth_test".into());
    let rule = "=".repeat(80);

    match cli.command {
        Commands::Authorize { capture } => {
            config.oauth.capture_callback = capture;
            let auth_manager = AuthManager::new(config.oauth)?;

            info!("Starting OAuth authorization flow...");
            let (auth_url, code) = auth_manager.authorize().await?;

            if capture && !code.is_empty() {
                // The code is a credential until exchanged: never print it.
                println!("Authorization captured and tokens saved.");
            } else {
                println!("\n{rule}\nPlease visit this URL to authorize:\n{auth_url}\n{rule}");
                println!(
                    "\nAfter authorization, run:\n  {program} exchange\nand paste the code when prompted."
                );
            }
        }

        Commands::Exchange { code } => {
            let code = match code {
                Some(code) => {
                    warn!(
                        "passing the authorization code as a CLI argument exposes it to \
                         shell history and process listings; prefer omitting it to enter via stdin"
                    );
                    code
                }
                None => {
                    use std::io::{self, Write};
                    print!("Enter authorization code: ");
                    io::stdout().flush()?;
                    let mut buf = String::new();
                    io::stdin().read_line(&mut buf)?;
                    let trimmed = buf.trim().to_owned();
                    anyhow::ensure!(!trimmed.is_empty(), "authorization code must not be empty");
                    trimmed
                }
            };
            let auth_manager = AuthManager::new(config.oauth)?;
            info!("Exchanging authorization code for tokens...");
            let tokens = auth_manager.exchange_code(code).await?;
            println!("\n{rule}\nTokens obtained and saved.");
            println!("Access token expires at: {}", tokens.expires_at);
            println!("Refresh token expires at: {}", tokens.refresh_expiry());
            println!("{rule}");
        }

        Commands::Refresh => {
            let auth_manager = AuthManager::new(config.oauth)?;
            // Presenting the current token as rejected refreshes it
            // unconditionally, through the same transaction a 401 uses.
            let current = auth_manager.get_access_token().await?;
            match auth_manager.refresh_rejected_token(&current).await {
                Ok(()) => {
                    let store = open_token_store(auth_manager.config());
                    let tokens = store.load()?;
                    println!("\n{rule}\nToken refreshed.");
                    println!("Access token expires at: {}", tokens.expires_at);
                    println!("{rule}");
                }
                Err(e) => {
                    error!("Token refresh failed: {}", e);
                    println!("\n{rule}\nToken refresh failed: {e}");
                    println!("You may need to restart the OAuth flow.\n{rule}");
                }
            }
        }

        Commands::Status => {
            println!("\n{rule}");
            match open_token_store(&config.oauth).load() {
                Ok(tokens) => {
                    let now = Timestamp::now();
                    let access_left = tokens.expires_at.duration_since(now);
                    println!(
                        "Access token: {} (expires {}, {} minutes)",
                        if tokens.is_valid() {
                            "VALID"
                        } else {
                            "EXPIRED"
                        },
                        tokens.expires_at,
                        access_left.as_secs() / 60
                    );
                    let refresh_left = tokens.refresh_expiry().duration_since(now);
                    let refresh_hours = refresh_left.as_secs() / 3600;
                    println!(
                        "Refresh token: {} (expires {}, {} days {} hours)",
                        if tokens.refresh_token_expired() {
                            "EXPIRED"
                        } else {
                            "VALID"
                        },
                        tokens.refresh_expiry(),
                        refresh_hours / 24,
                        refresh_hours % 24
                    );
                }
                Err(e) => {
                    println!("No readable tokens: {e}");
                    println!("Run '{program} authorize' to start the OAuth flow.");
                }
            }
            println!("{rule}");
        }

        Commands::TestApi { symbols } => {
            info!("Creating Schwab client...");
            let client = SchwabClient::new(config)?;
            let symbols: Vec<&str> = symbols.iter().map(String::as_str).collect();
            let listed = symbols.join(", ");
            info!("Requesting quotes for {listed}...");
            match client.get_quotes(&symbols).await {
                Ok(quotes) => {
                    println!("\n{rule}\nAPI access successful! Retrieved quotes for {listed}");
                    // The instrument types the built-in risk provider screens buys by.
                    for symbol in &symbols {
                        match quotes.quotes.get(*symbol) {
                            Some(quote) => println!(
                                "{symbol}: assetMainType {}, assetSubType {}",
                                serde_json::to_value(quote.asset_main_type)?,
                                serde_json::to_value(quote.asset_sub_type)?
                            ),
                            None => println!("{symbol}: no quote in the response"),
                        }
                    }
                    println!("Response:\n{}", serde_json::to_string_pretty(&quotes)?);
                    println!("{rule}");
                }
                Err(e) => {
                    error!("API request failed: {}", e);
                    println!("\n{rule}\nAPI access failed: {e}");
                    println!("Check your tokens and try refreshing or reauthorizing.\n{rule}");
                }
            }
        }

        Commands::SimulateExpiry { refresh_token } => {
            let store = open_token_store(&config.oauth);
            let mut tokens = match store.load() {
                Ok(tokens) => tokens,
                Err(e) => {
                    error!("No readable tokens: {e}");
                    println!("Run '{program} authorize' first to obtain tokens.");
                    return Ok(());
                }
            };
            let now = Timestamp::now();
            tokens.expires_at = now - SignedDuration::from_secs(60);
            if refresh_token {
                tokens.refresh_token_expires_at = Some(now - SignedDuration::from_secs(60));
            }
            store.save(&tokens)?;

            println!("\n{rule}\nToken expiry simulated:");
            println!("- Access token marked as expired");
            if refresh_token {
                println!("- Refresh token marked as expired");
            }
            println!("\nNow try running:\n  {program} refresh\n  {program} test-api\n{rule}");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Cli, Commands};
    use clap::{CommandFactory, Parser};

    fn symbols(args: &[&str]) -> Vec<String> {
        match Cli::try_parse_from(args)
            .expect("the arguments parse")
            .command
        {
            Commands::TestApi { symbols } => symbols,
            _ => panic!("not test-api"),
        }
    }

    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn test_api_quotes_spy_when_given_no_symbols() {
        assert_eq!(symbols(&["auth_test", "test-api"]), ["SPY"]);
    }

    #[test]
    fn test_api_quotes_each_symbol_it_is_given() {
        assert_eq!(
            symbols(&["auth_test", "test-api", "CNSWF", "TOITF", "MVEN", "SOBS"]),
            ["CNSWF", "TOITF", "MVEN", "SOBS"]
        );
    }
}
