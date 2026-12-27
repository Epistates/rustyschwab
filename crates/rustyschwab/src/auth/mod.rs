//! OAuth 2.0 authentication with PKCE and secure token storage.
//!
//! Provides complete OAuth flow implementation with automatic token refresh.

// Token storage module with secure backends
pub(crate) mod token_store;

// HTTP authorization header utilities
mod headers;

// Re-export token storage types for public API
pub use token_store::{
    EncryptedFileTokenStore, FileTokenStore, KeychainTokenStore, TokenSet, TokenStore,
};

// Re-export header utilities (used internally, but might be useful publicly)
pub use headers::{create_basic_header, create_bearer_header};

use crate::error::AuthError;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL};
use chrono::{DateTime, Duration, Utc};
use parking_lot::RwLock;
use ring::rand::SecureRandom;
use ring::{digest, rand as ring_rand};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

#[cfg(feature = "callback-server")]
use axum::{Router, extract::Query, response::Html, routing::get};

pub type AuthResult<T> = std::result::Result<T, AuthError>;

/// Notification types for token events
#[derive(Debug, Clone)]
pub enum TokenNotification {
    /// Access token will expire soon
    AccessTokenExpiring { seconds_remaining: i64 },
    /// Refresh token will expire soon
    RefreshTokenExpiring { hours_remaining: i64 },
    /// Refresh token has expired, OAuth flow needed
    RefreshTokenExpired,
    /// Token file was corrupted and recreated
    TokenFileCorrupted,
    /// New session created after token refresh
    SessionRecreated,
}

/// A token set's issue time and why the token endpoint refused it.
type Refused = (DateTime<Utc>, String);

/// A started authorization's state as another process can check it.
#[derive(Serialize, Deserialize)]
struct PendingState {
    state_sha256: String,
    created_at: i64,
}
fn state_digest(state: &str) -> String {
    digest::digest(&digest::SHA256, state.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// How long an authorization started by [`AuthManager::authorize`] stays
/// open: its state expires, and a capturing callback server stops waiting.
const AUTHORIZATION_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// The redirect Schwab sends back: a `code`, or an `error` when the user
/// declined or the request was refused (RFC 6749 §4.1.2.1).
#[cfg(feature = "callback-server")]
#[derive(Debug, Deserialize)]
struct CallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// The callback server's certificate chain and key: the configured PEM
/// files, or a self-signed certificate for `127.0.0.1` and `localhost`
/// made for this authorization, which the browser warns about once.
#[cfg(feature = "callback-server")]
fn callback_tls_identity(
    config: &OAuthConfig,
) -> AuthResult<(
    Vec<rustls::pki_types::CertificateDer<'static>>,
    rustls::pki_types::PrivateKeyDer<'static>,
)> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    if let (Some(cert_file), Some(key_file)) =
        (&config.callback_cert_file, &config.callback_key_file)
    {
        let unreadable = |file: &std::path::Path, e: &dyn std::fmt::Display| {
            AuthError::OAuthFlow(format!("Cannot read {}: {e}", file.display()))
        };
        let chain = CertificateDer::pem_file_iter(cert_file)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(|e| unreadable(cert_file, &e))?;
        if chain.is_empty() {
            return Err(unreadable(cert_file, &"no PEM certificate in it"));
        }
        let key = PrivateKeyDer::from_pem_file(key_file).map_err(|e| unreadable(key_file, &e))?;
        info!(
            "Callback server uses the certificate in {}",
            cert_file.display()
        );
        return Ok((chain, key));
    }

    let cert =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string(), "localhost".to_string()])
            .map_err(|e| {
                AuthError::OAuthFlow(format!("Failed to generate TLS certificate: {e}"))
            })?;
    info!(
        "Callback server uses a self-signed certificate — your browser will warn once; \
         choose 'Advanced → Proceed' to complete the flow, or set SCHWAB_CALLBACK_CERT_FILE \
         and SCHWAB_CALLBACK_KEY_FILE to a trusted one"
    );
    Ok((
        vec![CertificateDer::from(cert.cert.der().to_vec())],
        PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into()),
    ))
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OAuthConfig {
    pub app_key: String,
    pub app_secret: String,
    pub callback_url: String,
    pub auth_url: String,
    pub token_url: String,
    pub tokens_file: PathBuf,
    pub capture_callback: bool,
    pub auto_refresh: bool,
    pub refresh_buffer_seconds: i64,
    /// Enable PKCE (S256). Schwab's public OAuth docs and the battle-tested
    /// Python reference client (Schwabdev) do **not** use PKCE, so we default
    /// to `false`. Opt in only if you've verified Schwab accepts
    /// `code_challenge`/`code_verifier` for your app.
    #[serde(default)]
    pub pkce_enabled: bool,
    /// Token storage backend
    #[serde(default)]
    pub token_store_kind: TokenStoreKind,
    /// Allow callback server to bind to `0.0.0.0` (all interfaces).
    ///
    /// Default: `false` — binds to `127.0.0.1` only, which is what you
    /// want for the standard dev-machine flow.
    ///
    /// Only enable this if you're terminating TLS in front of this
    /// process with an HTTPS tunnel or reverse proxy (ngrok,
    /// cloudflared, an L7 LB, etc.). Exposes the callback port to
    /// your LAN/WAN while enabled.
    #[serde(default)]
    pub allow_external_callback: bool,
    /// PEM certificate chain for the local callback server, with
    /// [`callback_key_file`](Self::callback_key_file). Give it a
    /// certificate the browser trusts (for example from `mkcert 127.0.0.1`)
    /// and the sign-in completes without a certificate warning. Unset, the
    /// server makes a self-signed certificate for each authorization.
    #[serde(default)]
    pub callback_cert_file: Option<PathBuf>,
    /// PEM private key for [`callback_cert_file`](Self::callback_cert_file).
    #[serde(default)]
    pub callback_key_file: Option<PathBuf>,
    /// Callback function when tokens need user intervention (e.g., refresh token expiring)
    #[serde(skip)]
    pub on_token_notification: Option<Arc<dyn Fn(TokenNotification) + Send + Sync>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenStoreKind {
    /// Plain JSON file with 0600 permissions (basic security)
    File,
    /// Encrypted JSON file with ChaCha20Poly1305 AEAD (recommended)
    EncryptedFile,
    /// OS-native keychain/credential storage (best security)
    Keychain,
}

#[cfg(target_os = "macos")]
impl Default for TokenStoreKind {
    fn default() -> Self {
        tracing::debug!("Defaulting to Keychain storage on macOS");
        TokenStoreKind::Keychain
    }
}

#[cfg(not(target_os = "macos"))]
impl Default for TokenStoreKind {
    fn default() -> Self {
        tracing::debug!("Defaulting to EncryptedFile storage");
        TokenStoreKind::EncryptedFile
    }
}

impl std::fmt::Debug for OAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthConfig")
            .field("app_key", &"***")
            .field("app_secret", &"***")
            .field("callback_url", &self.callback_url)
            .field("auth_url", &self.auth_url)
            .field("token_url", &self.token_url)
            .field("tokens_file", &self.tokens_file)
            .field("capture_callback", &self.capture_callback)
            .field("auto_refresh", &self.auto_refresh)
            .field("refresh_buffer_seconds", &self.refresh_buffer_seconds)
            .field("callback_cert_file", &self.callback_cert_file)
            .field("callback_key_file", &self.callback_key_file)
            .field(
                "on_token_notification",
                &self.on_token_notification.is_some(),
            )
            .finish()
    }
}

impl Default for OAuthConfig {
    fn default() -> Self {
        Self {
            app_key: String::new(),
            app_secret: String::new(),
            callback_url: "https://127.0.0.1:8080".to_string(),
            auth_url: "https://api.schwabapi.com/v1/oauth/authorize".to_string(),
            token_url: "https://api.schwabapi.com/v1/oauth/token".to_string(),
            tokens_file: PathBuf::from("schwab_tokens.json"),
            capture_callback: false,
            auto_refresh: true,
            refresh_buffer_seconds: 61, // Refresh 61 seconds before expiry
            pkce_enabled: false,        // Schwab + reference client don't require PKCE
            token_store_kind: TokenStoreKind::default(),
            allow_external_callback: false, // Secure default: localhost only
            callback_cert_file: None,
            callback_key_file: None,
            on_token_notification: None,
        }
    }
}

/// Timeout for POSTs to `/oauth/token`. Matches Schwabdev's `requests`
/// default of 30 s (`tokens.py:275`); the Schwab token endpoint is
/// occasionally slow and a 10 s cap was spuriously timing out.
const OAUTH_TOKEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Retry config for transient 5xx at `/oauth/token`.
const OAUTH_TOKEN_RETRY_ATTEMPTS: u32 = 3;
const OAUTH_TOKEN_RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(250);

// TokenSet is now provided by token_store module and re-exported at the top

/// Tokens decode straight into [`SecretString`]s (whose `Debug` is redacted)
/// from a body buffer that is wiped on drop; see [`read_token_response`].
///
/// `token_type` and `expires_in` fall back to Schwab's `Bearer` and 30
/// minutes when omitted, and `expires_in` may be a string: Schwab has sent
/// `"3600"` from the same endpoint.
#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: SecretString,
    refresh_token: Option<SecretString>,
    id_token: Option<SecretString>,
    #[serde(default = "bearer")]
    token_type: String,
    #[serde(default = "access_token_lifetime", deserialize_with = "seconds")]
    expires_in: u64,
    scope: Option<String>,
}

fn bearer() -> String {
    "Bearer".into()
}

fn access_token_lifetime() -> u64 {
    1800
}

fn seconds<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Seconds {
        Number(u64),
        Text(String),
    }
    match Seconds::deserialize(deserializer)? {
        Seconds::Number(seconds) => Ok(seconds),
        Seconds::Text(text) => text
            .trim()
            .parse()
            .map_err(|_| serde::de::Error::custom("expires_in is not a whole number of seconds")),
    }
}

impl TokenResponse {
    fn into_token_set(self, issued_at: DateTime<Utc>) -> TokenSet {
        TokenSet::from_secrets(
            self.access_token,
            self.refresh_token.unwrap_or_else(|| SecretString::from("")),
            self.id_token.unwrap_or_else(|| SecretString::from("")),
            self.token_type,
            i64::try_from(self.expires_in).unwrap_or(i64::MAX),
            self.scope.unwrap_or_default(),
            issued_at,
        )
    }
}

/// Read a token endpoint reply into a buffer sized up front, so it never
/// reallocates and leaves an unwiped copy behind, and parse it without
/// letting serde quote any of it: a type error message can include the
/// offending value.
async fn read_token_response(mut response: reqwest::Response) -> Result<TokenResponse, String> {
    let limit = token_store::TOKEN_JSON_CAPACITY;
    let mut body = zeroize::Zeroizing::new(Vec::with_capacity(limit));
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > limit {
            return Err(format!("token response is over {limit} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|e| {
        format!(
            "{:?} error at line {} column {}",
            e.classify(),
            e.line(),
            e.column()
        )
    })
}

#[derive(Clone)]
pub struct AuthManager {
    config: OAuthConfig,
    tokens: Arc<RwLock<Option<TokenSet>>>,
    client: Arc<RwLock<reqwest::Client>>,
    refresh_lock: Arc<Mutex<()>>,
    refresh_task: Arc<RwLock<Option<tokio::task::JoinHandle<()>>>>,
    /// Optional PKCE verifier for the current auth session
    pkce_verifier: Arc<RwLock<Option<String>>>,
    /// OAuth state parameter for CSRF protection (RFC 6749 Section 10.12)
    oauth_state: Arc<RwLock<Option<(String, std::time::Instant)>>>,
    /// Pluggable token store
    token_store: Arc<dyn TokenStore + Send + Sync>,
    /// Last "hours-remaining" bucket we fired a `RefreshTokenExpiring`
    /// notification for. Prevents spamming a 30 s-tick-based modulo check
    /// that misfired or double-fired depending on scheduling jitter.
    last_notified_rt_hour: Arc<RwLock<Option<i64>>>,
    /// The token set the token endpoint refused (by issue time) and why:
    /// no refresh is attempted for it again.
    reauthorization: Arc<RwLock<Option<Refused>>>,
}

impl std::fmt::Debug for AuthManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthManager")
            .field("config", &self.config)
            .field("tokens", &"<tokens>")
            .field("client", &"<client>")
            .field("refresh_lock", &"<mutex>")
            .field("refresh_task", &self.refresh_task.read().is_some())
            .field("pkce", &self.config.pkce_enabled)
            .finish()
    }
}

// TokenStore trait and implementations are now provided by token_store module

/// Which OAuth grant is being exchanged — used to pick the right error
/// variant (`OAuthFlow` for initial auth, `RefreshFailed` for refresh)
/// and to tag log/span context.
#[derive(Debug, Clone, Copy)]
enum OAuthGrant {
    AuthCode,
    Refresh,
}

impl OAuthGrant {
    /// The RFC 6749 `grant_type` value, also the metric label.
    fn grant_type(self) -> &'static str {
        match self {
            OAuthGrant::AuthCode => "authorization_code",
            OAuthGrant::Refresh => "refresh_token",
        }
    }

    fn wrap(self, msg: impl Into<String>) -> AuthError {
        match self {
            OAuthGrant::AuthCode => AuthError::OAuthFlow(msg.into()),
            OAuthGrant::Refresh => AuthError::RefreshFailed(msg.into()),
        }
    }
}

/// Single code path for every `POST /oauth/token` call — handles Basic
/// auth header construction, form encoding, transient-5xx retry with
/// jittered backoff, JSON deserialization and the per-grant outcome metric.
///
/// Replaces two near-identical implementations that had drifted slightly
/// in error handling and header construction. 4xx responses are surfaced
/// immediately (no retry) since they indicate a protocol-level problem
/// that won't resolve on retry (bad code, invalid_grant, etc.).
async fn post_oauth_token(
    client: &reqwest::Client,
    config: &OAuthConfig,
    form: &[(&str, &str)],
    grant: OAuthGrant,
) -> AuthResult<TokenResponse> {
    let result = post_oauth_token_with_retry(client, config, form, grant).await;
    metrics::counter!(
        crate::metrics::TOKEN_REFRESH_TOTAL,
        "outcome" => if result.is_ok() { "success" } else { "failure" },
        "grant" => grant.grant_type(),
    )
    .increment(1);
    result
}

async fn post_oauth_token_with_retry(
    client: &reqwest::Client,
    config: &OAuthConfig,
    form: &[(&str, &str)],
    grant: OAuthGrant,
) -> AuthResult<TokenResponse> {
    let auth_header =
        zeroize::Zeroizing::new(create_basic_header(&config.app_key, &config.app_secret));
    // Single-use authorization codes must never be retried on timeout or 5xx.
    let max_attempts = match grant {
        OAuthGrant::AuthCode => 1,
        OAuthGrant::Refresh => OAUTH_TOKEN_RETRY_ATTEMPTS,
    };

    let mut last_err: Option<AuthError> = None;
    for attempt in 1..=max_attempts {
        let result = client
            .post(&config.token_url)
            .header("Authorization", auth_header.as_str())
            .header("Content-Type", "application/x-www-form-urlencoded")
            .form(form)
            .send()
            .await;

        let response = match result {
            Ok(r) => r,
            Err(e) => {
                // Network / timeout — retry only for repeatable grants.
                let err = grant.wrap(format!("oauth request error: {e}"));
                last_err = Some(err);
                if attempt < max_attempts {
                    backoff(attempt).await;
                    continue;
                }
                break;
            }
        };

        let status = response.status();
        if status.is_success() {
            return read_token_response(response)
                .await
                .map_err(|e| grant.wrap(format!("failed to parse token response: {e}")));
        }

        // Do not propagate token endpoint bodies: a proxy can echo credentials.

        // 5xx: transient — retry only for repeatable grants. 4xx: fatal — return immediately.
        if status.is_server_error() {
            warn!(
                "oauth token endpoint returned {} on attempt {}/{}",
                status, attempt, max_attempts
            );
            last_err = Some(grant.wrap(format!("oauth token endpoint returned {status}")));
            if attempt < max_attempts {
                backoff(attempt).await;
                continue;
            }
            break;
        }

        // A refused refresh grant (`invalid_grant`: expired, revoked, or
        // replaced by a newer authorization) is final until someone
        // authorizes again.
        if matches!(grant, OAuthGrant::Refresh)
            && matches!(
                status,
                reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::UNAUTHORIZED
            )
        {
            return Err(AuthError::ReauthorizationRequired(format!(
                "Schwab refused the refresh token ({status}); it was revoked, replaced \
                 by a newer authorization, or expired"
            )));
        }
        return Err(grant.wrap(format!("oauth token endpoint returned {status}")));
    }

    Err(last_err.unwrap_or_else(|| grant.wrap("oauth token request failed")))
}

/// Exponential jittered backoff between `/oauth/token` retries.
async fn backoff(attempt: u32) {
    let base = OAUTH_TOKEN_RETRY_BASE * 2u32.saturating_pow(attempt - 1);
    let jitter_ms: u64 = (rand::random::<u64>() % 100) + 1;
    tokio::time::sleep(base + std::time::Duration::from_millis(jitter_ms)).await;
}

/// The token store `config` selects, the same one [`AuthManager`] reads and
/// writes. Tools that inspect or edit saved tokens go through this rather
/// than the file, whose format depends on the store kind.
pub fn open_token_store(config: &OAuthConfig) -> Arc<dyn TokenStore + Send + Sync> {
    match config.token_store_kind {
        TokenStoreKind::File => {
            tracing::info!("Using FileTokenStore (basic security: 0600 permissions only)");
            Arc::new(FileTokenStore::new(config.tokens_file.clone()))
        }
        TokenStoreKind::EncryptedFile => {
            tracing::info!(
                "Using EncryptedFileTokenStore (ChaCha20Poly1305 encryption + 0600 permissions)"
            );
            Arc::new(EncryptedFileTokenStore::new(config.tokens_file.clone()))
        }
        TokenStoreKind::Keychain => {
            tracing::info!("Using KeychainTokenStore (OS-native credential storage)");
            Arc::new(KeychainTokenStore::new(
                "rustyschwab".to_string(),
                config.app_key.clone(),
            ))
        }
    }
}

impl AuthManager {
    pub fn new(config: OAuthConfig) -> AuthResult<Self> {
        // Validate app key and secret lengths per Schwab requirements (matching Python reference)
        if config.app_key.is_empty() {
            return Err(AuthError::MissingConfig(
                "App key cannot be empty".to_string(),
            ));
        }
        if config.app_secret.is_empty() {
            return Err(AuthError::MissingConfig(
                "App secret cannot be empty".to_string(),
            ));
        }
        // The token endpoint receives the app secret: never somewhere else,
        // or over plain HTTP, however the manager was built.
        for (url, field) in [
            (&config.token_url, "token_url"),
            (&config.auth_url, "auth_url"),
        ] {
            crate::config::SchwabConfig::validate_url_domain(url, field)
                .map_err(|e| AuthError::MissingConfig(e.to_string()))?;
        }

        // Schwab issues several key/secret length variants, but they are
        // always even-length and at least 32 chars combined — the same
        // heuristic Schwabdev adopted in 3.0.4 after exact-length checks
        // started rejecting newly issued credentials.
        let key_len = config.app_key.len();
        let secret_len = config.app_secret.len();
        if !key_len.is_multiple_of(2) || !secret_len.is_multiple_of(2) || key_len + secret_len < 32
        {
            return Err(AuthError::MissingConfig(format!(
                "App key or app secret likely invalid: lengths must be even and total at \
                 least 32 chars (got key={key_len}, secret={secret_len})"
            )));
        }

        // Validate callback URL (must be HTTPS and no trailing slash) - matching SchwabConfig
        let callback = url::Url::parse(&config.callback_url)
            .map_err(|e| AuthError::MissingConfig(format!("Invalid callback URL: {e}")))?;
        if callback.scheme() != "https" || config.callback_url.ends_with('/') {
            return Err(AuthError::MissingConfig(
                "Callback URL must use HTTPS and cannot end with '/'".to_string(),
            ));
        }
        if config.callback_cert_file.is_some() != config.callback_key_file.is_some() {
            return Err(AuthError::MissingConfig(
                "Set both callback_cert_file and callback_key_file, or neither".to_string(),
            ));
        }

        let manager = Self {
            config: config.clone(),
            tokens: Arc::new(RwLock::new(None)),
            client: Arc::new(RwLock::new(
                reqwest::Client::builder()
                    .timeout(OAUTH_TOKEN_TIMEOUT)
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .build()
                    .map_err(|e| AuthError::OAuthFlow(e.to_string()))?,
            )),
            refresh_lock: Arc::new(Mutex::new(())),
            refresh_task: Arc::new(RwLock::new(None)),
            pkce_verifier: Arc::new(RwLock::new(None)),
            oauth_state: Arc::new(RwLock::new(None)),
            last_notified_rt_hour: Arc::new(RwLock::new(None)),
            reauthorization: Arc::new(RwLock::new(None)),
            token_store: open_token_store(&config),
        };

        // Try to load existing tokens
        match manager.load_tokens() {
            Ok(tokens) => {
                *manager.tokens.write() = Some(tokens);
            }
            // A first run: nothing stored yet.
            Err(e) if token_store::is_absent(&e) => {
                info!("No stored tokens; authorization is required");
            }
            Err(e) => {
                warn!(error = %e, "Could not load stored tokens; authorization may be required");
                if let Some(ref notify) = config.on_token_notification {
                    notify(TokenNotification::TokenFileCorrupted);
                }
            }
        }

        Ok(manager)
    }

    /// Returns a reference to the OAuth configuration
    pub fn config(&self) -> &OAuthConfig {
        &self.config
    }

    pub async fn start(&self) -> AuthResult<()> {
        // Load tokens from file if they exist
        if let Ok(tokens) = self.store_load().await {
            *self.tokens.write() = Some(tokens);
        }

        // Start the auto-refresh task if enabled and none is running. The
        // check and the task's registration are one step under the write
        // lock, so `start()` calls that race (re-inits from an embedding
        // server, say) leave one task, which the last handle's drop stops;
        // a task started between another call's check and its registration
        // was never stopped.
        if self.config.auto_refresh {
            let started = {
                let mut task = self.refresh_task.write();
                let running = task.as_ref().is_some_and(|h| !h.is_finished());
                if !running {
                    *task = Some(self.spawn_refresh_task());
                }
                !running
            };
            if started {
                after_refresh_decision();
            }
        }

        Ok(())
    }

    pub async fn get_access_token(&self) -> AuthResult<String> {
        // Check if we have valid tokens
        {
            let token_guard = self.tokens.read();
            if let Some(tokens) = token_guard.as_ref()
                && tokens.is_valid()
                && !tokens.needs_refresh(self.config.refresh_buffer_seconds)
            {
                return tokens.access_token();
            }
        } // Drop lock before await

        // Need to refresh or get new tokens
        self.ensure_valid_tokens().await?;

        self.tokens
            .read()
            .as_ref()
            .ok_or(AuthError::TokenExpired)?
            .access_token()
    }

    pub async fn ensure_valid_tokens(&self) -> AuthResult<()> {
        self.refresh_if_needed(None).await
    }

    /// Refresh only if the broker-rejected access token is still current.
    /// Concurrent 401s reuse the winning refresh instead of rotating again.
    pub async fn refresh_rejected_token(&self, rejected: &str) -> AuthResult<()> {
        self.refresh_if_needed(Some(rejected)).await
    }

    async fn refresh_if_needed(&self, rejected: Option<&str>) -> AuthResult<()> {
        let _lock = self.refresh_lock.lock().await;
        let _process_lock = token_store::refresh_lock(&self.config.tokens_file).await?;
        // Another process may already have committed a newer token.
        // Compare strictly at second precision (`>`) so a disk token from the
        // same second never overwrites a fresher live token in memory whose save
        // failed; `issued_at` is normalized to whole seconds at grant time.
        if let Ok(stored) = self.store_load().await {
            let mut current = self.tokens.write();
            if current
                .as_ref()
                .is_none_or(|t| stored.issued_at.timestamp() > t.issued_at.timestamp())
            {
                *current = Some(stored);
            }
        }
        let old = self.tokens.read().clone().ok_or_else(|| {
            AuthError::ReauthorizationRequired("no tokens are stored; authorize first".into())
        })?;
        // The token endpoint already refused these tokens: do not ask again
        // until they change (another process or `authorize` saved new ones).
        if let Some((issued_at, reason)) = self.reauthorization.read().as_ref()
            && *issued_at == old.issued_at
        {
            return Err(AuthError::ReauthorizationRequired(reason.clone()));
        }
        if let Some(rejected) = rejected {
            if old.access_token()? != rejected && old.is_valid() {
                return Ok(());
            }
        } else if old.is_valid() && !old.needs_refresh(self.config.refresh_buffer_seconds) {
            return Ok(());
        }
        let remaining = (old
            .refresh_token_expires_at
            .unwrap_or(old.issued_at + Duration::days(7))
            - Utc::now())
        .num_seconds();
        // A refresh token in its last hour still refreshes: refusing it would
        // fail every call from the moment the access token lapses until the
        // refresh token does. `TokenNotification::RefreshTokenExpiring` is the
        // warning to authorize again before then.
        if remaining <= 0 {
            return Err(AuthError::ReauthorizationRequired(
                "the refresh token expired (seven days after authorization)".into(),
            ));
        }
        let refresh_token = zeroize::Zeroizing::new(old.refresh_token()?);
        if refresh_token.is_empty() {
            return Err(AuthError::MissingRefreshToken);
        }
        let mut new_tokens = match self.refresh_tokens(&refresh_token).await {
            Ok(tokens) => tokens,
            Err(AuthError::ReauthorizationRequired(reason)) => {
                *self.reauthorization.write() = Some((old.issued_at, reason.clone()));
                return Err(AuthError::ReauthorizationRequired(reason));
            }
            Err(error) => return Err(error),
        };
        // Schwab's refresh grant does not extend the original authorization's
        // seven-day lifetime, even if the returned credential string changes.
        new_tokens.refresh_token_expires_at = Some(
            old.refresh_token_expires_at
                .unwrap_or(old.issued_at + Duration::days(7)),
        );
        // The tokens are live the moment Schwab issues them: use them now and
        // persist second. A store that fails (a locked keychain, a full disk)
        // must not discard a credential that works, or every later call would
        // refresh again, and a rotated refresh token would be lost.
        *self.tokens.write() = Some(new_tokens.clone());
        if let Err(error) = self.store_save(new_tokens).await {
            warn!(
                %error,
                "refreshed tokens are in use but could not be saved; \
                 they will be lost at restart unless the next save succeeds"
            );
        }
        Ok(())
    }

    /// Start an authorization: log the consent URL and, with
    /// [`capture_callback`](OAuthConfig::capture_callback), wait for the
    /// redirect and store the tokens. Returns the URL and the captured code
    /// (empty without capture). [`authorize_with`](Self::authorize_with)
    /// hands the URL to you instead of the log.
    pub async fn authorize(&self) -> AuthResult<(String, String)> {
        self.authorize_with(|url| info!("Open this URL in your browser:\n{url}"))
            .await
    }

    /// [`authorize`](Self::authorize), calling `on_url` with the consent URL
    /// before waiting for the redirect, so the application can show it or
    /// open a browser while the callback server listens.
    pub async fn authorize_with(
        &self,
        on_url: impl FnOnce(&str) + Send,
    ) -> AuthResult<(String, String)> {
        // Generate OAuth state parameter for CSRF protection (RFC 6749 Section 10.12)
        // Using UUID v4 provides sufficient entropy for secure state tokens
        let state = uuid::Uuid::new_v4().to_string();
        *self.oauth_state.write() = Some((state.clone(), std::time::Instant::now()));
        // Also on disk (a digest, private), so a redirect pasted into another
        // process sharing this token file is still checked against it.
        let pending = serde_json::to_vec(&PendingState {
            state_sha256: state_digest(&state),
            created_at: Utc::now().timestamp_millis(),
        })
        .map_err(|e| AuthError::OAuthFlow(e.to_string()))?;
        let path = self.pending_state_path();
        tokio::task::spawn_blocking(move || crate::security::secure_file_write(&path, &pending))
            .await
            .map_err(|e| AuthError::TokenStorage(std::io::Error::other(e)))?
            .map_err(|e| AuthError::OAuthFlow(format!("Cannot record the OAuth state: {e}")))?;
        debug!("Generated OAuth state parameter for CSRF protection");

        let mut url = url::Url::parse(&self.config.auth_url)
            .map_err(|_| AuthError::OAuthFlow("Invalid authorization URL".into()))?;
        url.query_pairs_mut()
            .append_pair("client_id", &self.config.app_key)
            .append_pair("redirect_uri", &self.config.callback_url)
            .append_pair("state", &state);
        if self.config.pkce_enabled {
            let verifier = Self::generate_code_verifier()?;
            let challenge = Self::code_challenge_s256(&verifier);
            *self.pkce_verifier.write() = Some(verifier);
            url.query_pairs_mut()
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256");
        }
        let auth_url = url.to_string();
        on_url(&auth_url);

        if self.config.capture_callback {
            // Start local server to capture callback
            let auth_code = self.capture_callback_code().await?;
            let tokens = self.exchange_code_for_tokens(&auth_code).await?;
            *self.tokens.write() = Some(tokens.clone());
            self.store_save(tokens).await?;
            Ok((auth_url, auth_code))
        } else {
            Ok((auth_url, String::new()))
        }
    }

    pub async fn exchange_code(&self, code: String) -> AuthResult<TokenSet> {
        // Validate input
        if code.trim().is_empty() {
            return Err(AuthError::OAuthFlow(
                "Authorization code is empty".to_string(),
            ));
        }

        // The whole redirect, or the `code` value copied out of it. Schwab's
        // codes are dotted (`C0.<base64>.<base64>@`) and arrive
        // percent-encoded (`...%40`); a bare value is decoded the way the
        // query parser decodes one taken from the URL.
        let code = code.trim();
        let extracted_code = if code.starts_with("https://") || code.starts_with("http://") {
            self.extract_code_from_callback_url(code).await?
        } else {
            urlencoding::decode(code)
                .map_err(|_| {
                    AuthError::OAuthFlow("Authorization code is not valid UTF-8".to_string())
                })?
                .into_owned()
        };

        // Catch a mangled paste (several parameters, a fragment, spaces)
        // without guessing at Schwab's alphabet.
        let code_without_at = extracted_code.trim_end_matches('@');
        if code_without_at
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "&=?#/".contains(c))
        {
            return Err(AuthError::OAuthFlow(
                "Invalid authorization code format: paste the whole redirect URL or only the \
                 value of its `code` parameter"
                    .to_string(),
            ));
        }

        if code_without_at.len() < 10 {
            return Err(AuthError::OAuthFlow(
                "Authorization code too short - may be truncated or invalid".to_string(),
            ));
        }

        self.exchange_code_for_tokens(&extracted_code).await
    }

    /// Accept `supplied` as the state of the authorization this manager
    /// (or, through the pending-state file, another process using the same
    /// token file) started, once, within [`AUTHORIZATION_TTL`].
    fn consume_callback_state(&self, supplied: Option<&str>) -> AuthResult<()> {
        let refused = || {
            AuthError::OAuthFlow(
                "Missing, invalid, expired, or already consumed OAuth state".into(),
            )
        };
        let supplied = supplied.ok_or_else(refused)?;
        let path = self.pending_state_path();
        {
            let mut pending = self.oauth_state.write();
            if let Some((expected, created)) = pending.as_ref()
                && supplied == expected
                && created.elapsed() < AUTHORIZATION_TTL
            {
                *pending = None;
                let _ = std::fs::remove_file(&path);
                return Ok(());
            }
        }
        // `authorize` ran in another process (a CLI that prints the URL and
        // exits, then exchanges the pasted redirect): its state is on disk,
        // as a digest.
        let stored: PendingState = crate::security::read_private_file(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(refused)?;
        let age = Utc::now().timestamp_millis() - stored.created_at;
        if stored.state_sha256 != state_digest(supplied)
            || !(0..AUTHORIZATION_TTL.as_millis() as i64).contains(&age)
        {
            return Err(refused());
        }
        std::fs::remove_file(&path).map_err(|_| refused())?;
        Ok(())
    }

    /// Offload [`Self::consume_callback_state`] onto the blocking pool.
    async fn consume_callback_state_async(&self, supplied: Option<String>) -> AuthResult<()> {
        let manager = self.clone();
        tokio::task::spawn_blocking(move || manager.consume_callback_state(supplied.as_deref()))
            .await
            .map_err(|e| AuthError::TokenStorage(std::io::Error::other(e)))?
    }

    /// Where a started authorization's state waits, beside the token file.
    fn pending_state_path(&self) -> PathBuf {
        self.config.tokens_file.with_extension("oauth-state")
    }

    async fn extract_code_from_callback_url(&self, url: &str) -> AuthResult<String> {
        // Parse URL to extract code and state parameters
        let parsed = url::Url::parse(url)
            .map_err(|e| AuthError::InvalidCallbackUrl(format!("Invalid callback URL: {}", e)))?;

        // Extract state parameter and validate CSRF token (RFC 6749 Section 10.12)
        let callback_state = parsed
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.into_owned());

        self.consume_callback_state_async(callback_state).await?;

        // Extract code from query parameters.
        //
        // `url::Url::query_pairs` already URL-decodes values — matches
        // Python's `urllib.parse.unquote`. The previous implementation only
        // stripped a trailing `%40` hack which would have left other
        // percent-encoded characters raw; `query_pairs` handles the full
        // percent-decoding for us.
        let code = parsed
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.into_owned())
            .ok_or_else(|| {
                AuthError::OAuthFlow("Callback URL missing 'code' parameter".to_string())
            })?;

        // Schwab's codes end in `@` (`%40` in the redirect), and the token
        // exchange wants it; Schwabdev's earlier releases re-appended it
        // after cutting the code at `%40`.
        let decoded = if code.ends_with('@') {
            code
        } else {
            format!("{}@", code)
        };

        Ok(decoded)
    }

    async fn exchange_code_for_tokens(&self, code: &str) -> AuthResult<TokenSet> {
        // Every Schwab code ends in `@`; restore one lost in a copy.
        let code_with_at = if !code.ends_with('@') {
            format!("{}@", code)
        } else {
            code.to_string()
        };

        debug!("Exchanging code for tokens");
        debug!("Token URL: {}", self.config.token_url);
        debug!("Redirect URI: {}", self.config.callback_url);
        debug!(
            "Code length: {}, ends with @: {}",
            code_with_at.len(),
            code_with_at.ends_with('@')
        );
        debug!(
            "App Key length: {}, Secret length: {}",
            self.config.app_key.len(),
            self.config.app_secret.len()
        );

        let mut form_params: Vec<(&str, &str)> = vec![
            ("grant_type", OAuthGrant::AuthCode.grant_type()),
            ("code", code_with_at.as_str()),
            ("redirect_uri", self.config.callback_url.as_str()),
        ];
        let verifier = if self.config.pkce_enabled {
            // CRITICAL: Take (consume) the verifier to enforce single-use per RFC 7636
            // This prevents accidental reuse and ensures spec compliance
            Some(self.pkce_verifier.write().take().ok_or_else(|| {
                AuthError::OAuthFlow(
                    "PKCE enabled but no code verifier found. Call authorize() first.".to_string(),
                )
            })?)
        } else {
            None
        };
        if let Some(verifier) = verifier.as_deref() {
            form_params.push(("code_verifier", verifier));
            // Verifier is now consumed and cannot be reused
        }

        let client = self.client.read().clone();
        // Lifetimes count from the request, not the reply: a slow or retried
        // exchange must not make the tokens look longer-lived than they are.
        let requested_at = Utc::now();
        let token_response =
            post_oauth_token(&client, &self.config, &form_params, OAuthGrant::AuthCode).await?;

        let tokens = token_response.into_token_set(requested_at);

        let _file_lock = token_store::refresh_lock(&self.config.tokens_file).await?;
        // Tokens are live as soon as Schwab issues them: update memory and
        // clear any prior reauthorization refusal before persisting to disk.
        *self.tokens.write() = Some(tokens.clone());
        *self.reauthorization.write() = None;
        self.store_save(tokens.clone()).await?;

        Ok(tokens)
    }

    async fn refresh_tokens(&self, refresh_token: &str) -> AuthResult<TokenSet> {
        debug!("Refreshing access token");

        let client = self.client.read().clone();
        let requested_at = Utc::now();
        let mut token_response = post_oauth_token(
            &client,
            &self.config,
            &[
                ("grant_type", OAuthGrant::Refresh.grant_type()),
                ("refresh_token", refresh_token),
            ],
            OAuthGrant::Refresh,
        )
        .await?;

        // Keep the same refresh token if not provided
        if token_response.refresh_token.is_none() {
            token_response.refresh_token = Some(SecretString::from(refresh_token));
        }

        let tokens = token_response.into_token_set(requested_at);

        info!(
            "Token refreshed successfully, expires at: {}",
            tokens.expires_at
        );

        Ok(tokens)
    }

    /// Spawn the auto-refresh task, for `start` to register.
    fn spawn_refresh_task(&self) -> tokio::task::JoinHandle<()> {
        // The worker must not own the handle that controls its own lifetime.
        let mut manager = self.clone();
        manager.refresh_task = Arc::new(RwLock::new(None));
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            // The last refresh failure logged, so a lasting one is logged
            // once rather than every tick.
            let mut failing: Option<String> = None;
            loop {
                interval.tick().await;
                let remaining = manager
                    .tokens
                    .read()
                    .as_ref()
                    .and_then(|t| t.refresh_token_expires_at)
                    .map(|t| (t - Utc::now()).num_seconds());
                if let Some(remaining) = remaining {
                    // Each hour of the last twelve notifies once; expiry is
                    // its own bucket, so the last hour's notice does not
                    // swallow the expiry one.
                    let hour = if remaining <= 0 { -1 } else { remaining / 3600 };
                    let notify = {
                        let mut last = manager.last_notified_rt_hour.write();
                        let changed = remaining <= 43200 && *last != Some(hour);
                        if changed {
                            *last = Some(hour);
                        }
                        changed
                    };
                    if notify && let Some(ref callback) = manager.config.on_token_notification {
                        callback(if remaining <= 0 {
                            TokenNotification::RefreshTokenExpired
                        } else {
                            TokenNotification::RefreshTokenExpiring {
                                hours_remaining: hour.max(0),
                            }
                        });
                    }
                }
                match manager.ensure_valid_tokens().await {
                    Ok(()) => failing = None,
                    Err(error) => {
                        let message = error.to_string();
                        if failing.as_deref() != Some(message.as_str()) {
                            if error.requires_reauthorization() {
                                tracing::error!(%error, "Automatic token refresh needs a new authorization");
                            } else {
                                warn!(%error, "Automatic token refresh failed");
                            }
                            failing = Some(message);
                        }
                    }
                }
            }
        })
    }

    #[cfg(feature = "callback-server")]
    async fn capture_callback_code(&self) -> AuthResult<String> {
        use std::sync::Arc;
        use tokio::sync::oneshot;

        let (tx, rx) = oneshot::channel();
        let tx = Arc::new(Mutex::new(Some(tx)));

        // OAuth callback handler
        let html_response = |body: String| {
            (
                [
                    (axum::http::header::CACHE_CONTROL, "no-store"),
                    (axum::http::header::REFERRER_POLICY, "no-referrer"),
                ],
                Html(body),
            )
        };
        let callback_handler = {
            let tx = tx.clone();
            let manager = self.clone();
            move |Query(params): Query<CallbackParams>| {
                let manager = manager.clone();
                async move {
                    if manager
                        .consume_callback_state_async(params.state)
                        .await
                        .is_err()
                    {
                        return html_response(
                            "Invalid or expired authorization callback".to_string(),
                        );
                    }
                    let outcome = match (params.code, params.error) {
                        // Extract code and add @ like Python reference does
                        (Some(code), None) if !code.is_empty() => Ok(if code.ends_with('@') {
                            code
                        } else {
                            format!("{code}@")
                        }),
                        (_, Some(error)) if error == "access_denied" => {
                            Err(AuthError::AuthorizationDenied)
                        }
                        (_, Some(error)) => Err(AuthError::OAuthFlow(format!(
                            "Authorization failed: {}",
                            error.chars().take(64).collect::<String>()
                        ))),
                        _ => Err(AuthError::OAuthFlow(
                            "Authorization callback carried no code".into(),
                        )),
                    };
                    let succeeded = outcome.is_ok();
                    if let Some(tx) = tx.lock().await.take() {
                        let _ = tx.send(outcome);
                    }
                    if !succeeded {
                        return html_response(
                            "Authorization was not granted; return to your application."
                                .to_string(),
                        );
                    }

                    html_response(
                        r#"<!DOCTYPE html>
                    <html>
                    <head>
                        <title>Authorization Successful</title>
                        <style>
                            body {
                                font-family: system-ui, -apple-system, sans-serif;
                                display: flex;
                                justify-content: center;
                                align-items: center;
                                height: 100vh;
                                margin: 0;
                                background: linear-gradient(135deg, #667eea 0%, #764ba2 100%);
                            }
                            .container {
                                background: white;
                                padding: 2rem;
                                border-radius: 10px;
                                box-shadow: 0 10px 40px rgba(0,0,0,0.2);
                                text-align: center;
                            }
                            .success { color: #48bb78; font-size: 3rem; }
                        </style>
                    </head>
                    <body>
                        <div class="container">
                            <div class="success">✓</div>
                            <h1>Authorization Successful!</h1>
                            <p>You can close this window and return to your application.</p>
                        </div>
                    </body>
                    </html>"#
                            .to_string(),
                    )
                }
            }
        };

        // Build router
        let callback_path = url::Url::parse(&self.config.callback_url)
            .map_err(|_| AuthError::InvalidCallbackUrl("Invalid URL".into()))?;
        let app = Router::new().route(callback_path.path(), get(callback_handler));

        // Parse callback URL to get port
        let callback_url = url::Url::parse(&self.config.callback_url)
            .map_err(|e| AuthError::InvalidCallbackUrl(e.to_string()))?;

        // Where Schwab will redirect: `https://127.0.0.1` means 443, which
        // Linux only lets a privileged process bind; register a URL with a
        // port (`https://127.0.0.1:8080`) to avoid that.
        let port = callback_url.port_or_known_default().unwrap_or(443);

        // Determine bind address based on security configuration
        let addr = if self.config.allow_external_callback {
            warn!(
                "⚠️  SECURITY: OAuth callback server binding to 0.0.0.0:{} \
                 (all network interfaces). This exposes the callback to your LAN/WAN — \
                 only enable when terminating TLS in front of this process \
                 (ngrok / cloudflared / reverse proxy).",
                port
            );
            std::net::SocketAddr::from(([0, 0, 0, 0], port))
        } else {
            // Secure default: bind to localhost only
            info!(
                "OAuth callback server binding to 127.0.0.1:{} (localhost only)",
                port
            );
            std::net::SocketAddr::from(([127, 0, 0, 1], port))
        };

        if self.config.allow_external_callback {
            // A TLS-terminating tunnel / reverse proxy sits in front of
            // this process and forwards plain HTTP — serve HTTP here.
            let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| {
                AuthError::OAuthFlow(format!("Failed to bind to port {}: {}", port, e))
            })?;
            let shutdown = Arc::new(tokio::sync::Notify::new());
            let shutdown_wait = shutdown.clone();
            let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                shutdown_wait.notified().await;
            });
            let mut server_task = tokio::spawn(async move { server.await });

            let wait = async {
                tokio::select! {
                    code = rx => {
                        let outcome = code.map_err(|_| {
                            AuthError::OAuthFlow("Failed to receive authorization code".to_string())
                        })?;
                        // Signal graceful shutdown so the HTML response flushes
                        // before the listener closes.
                        shutdown.notify_waiters();
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            &mut server_task,
                        )
                        .await;
                        outcome
                    }
                    result = &mut server_task => Err(AuthError::OAuthFlow(format!(
                        "Callback server stopped unexpectedly: {result:?}"
                    ))),
                }
            };
            // The authorization's state expires with it; waiting longer
            // could never succeed.
            tokio::time::timeout(AUTHORIZATION_TTL, wait)
                .await
                .unwrap_or_else(|_| {
                    shutdown.notify_waiters();
                    Err(AuthError::OAuthFlow(
                        "Timed out waiting for the authorization callback".into(),
                    ))
                })
        } else {
            // Schwab requires an https:// callback URL, so the browser
            // opens a TLS connection straight to this server — a plain
            // HTTP listener would fail the handshake and the code would
            // never arrive.
            let (chain, key) = callback_tls_identity(&self.config)?;

            // Name the aws-lc-rs provider (its defaults include post-quantum
            // key exchange), so the choice never depends on which rustls
            // features other crates switch on or on a process default.
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let server_config = rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| AuthError::OAuthFlow(format!("TLS config error: {e}")))?
                .with_no_client_auth()
                .with_single_cert(chain, key)
                .map_err(|e| AuthError::OAuthFlow(format!("TLS config error: {e}")))?;

            let rustls_config =
                axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(server_config));

            let handle = axum_server::Handle::new();
            let server = axum_server::bind_rustls(addr, rustls_config)
                .handle(handle.clone())
                .serve(app.into_make_service());
            let mut server_task = tokio::spawn(server);

            let wait = async {
                tokio::select! {
                    code = rx => {
                        let outcome = code.map_err(|_| {
                            AuthError::OAuthFlow("Failed to receive authorization code".to_string())
                        })?;
                        handle.graceful_shutdown(Some(std::time::Duration::from_secs(2)));
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            &mut server_task,
                        )
                        .await;
                        outcome
                    }
                    result = &mut server_task => Err(AuthError::OAuthFlow(format!(
                        "Callback server stopped unexpectedly: {result:?}"
                    ))),
                }
            };
            // The authorization's state expires with it; waiting longer
            // could never succeed.
            tokio::time::timeout(AUTHORIZATION_TTL, wait)
                .await
                .unwrap_or_else(|_| {
                    handle.graceful_shutdown(Some(std::time::Duration::from_secs(1)));
                    Err(AuthError::OAuthFlow(
                        "Timed out waiting for the authorization callback".into(),
                    ))
                })
        }
    }

    #[cfg(not(feature = "callback-server"))]
    async fn capture_callback_code(&self) -> AuthResult<String> {
        Err(AuthError::OAuthFlow(
            "Callback server not enabled. Enable the 'callback-server' feature \
             or manually copy the authorization code."
                .to_string(),
        ))
    }

    /// Load through the store on the blocking pool: every store does file,
    /// lock or keychain I/O that must not stall an async worker.
    async fn store_load(&self) -> AuthResult<TokenSet> {
        let store = self.token_store.clone();
        tokio::task::spawn_blocking(move || store.load())
            .await
            .map_err(|e| AuthError::TokenStorage(std::io::Error::other(e)))?
    }

    /// Save through the store on the blocking pool; see [`Self::store_load`].
    async fn store_save(&self, tokens: TokenSet) -> AuthResult<()> {
        let store = self.token_store.clone();
        tokio::task::spawn_blocking(move || store.save(&tokens))
            .await
            .map_err(|e| AuthError::TokenStorage(std::io::Error::other(e)))??;
        debug!("Tokens saved");
        Ok(())
    }

    /// Synchronous load, for the constructor only.
    fn load_tokens(&self) -> AuthResult<TokenSet> {
        let tokens = self.token_store.load()?;
        debug!("Tokens loaded");
        Ok(tokens)
    }

    /// Whether the current access token is valid right now. It lasts 30
    /// minutes; [`ensure_valid_tokens`](Self::ensure_valid_tokens) refreshes
    /// it from the refresh token, which is what decides whether a new
    /// authorization is needed.
    pub fn has_valid_tokens(&self) -> bool {
        self.tokens
            .read()
            .as_ref()
            .map(|t| t.is_valid())
            .unwrap_or(false)
    }

    /// Get the underlying HTTP client (for use by Client)
    pub fn get_http_client(&self) -> Arc<RwLock<reqwest::Client>> {
        self.client.clone()
    }

    fn generate_code_verifier() -> AuthResult<String> {
        // 43-128 chars, use 32 bytes random then base64url encode without padding
        let rng = ring_rand::SystemRandom::new();
        let mut bytes = [0u8; 32];
        rng.fill(&mut bytes).map_err(|_| {
            AuthError::OAuthFlow(
                "Failed to generate PKCE verifier - cryptographic RNG unavailable".to_string(),
            )
        })?;
        Ok(BASE64_URL.encode(bytes))
    }

    fn code_challenge_s256(verifier: &str) -> String {
        let digest = digest::digest(&digest::SHA256, verifier.as_bytes());
        BASE64_URL.encode(digest.as_ref())
    }
}

impl Drop for AuthManager {
    fn drop(&mut self) {
        // `AuthManager` is `Clone` and every clone shares this Arc.
        // Only the *last* clone may abort the auto-refresh task —
        // previously the first dropped clone (e.g. one handed to a
        // short-lived `StreamClient`) silently killed token refresh
        // for the whole process.
        if Arc::strong_count(&self.refresh_task) == 1
            && let Some(task) = self.refresh_task.write().take()
        {
            task.abort();
        }
    }
}

#[cfg(test)]
thread_local! {
    /// A unit test's code to run once, on this thread, at
    /// [`after_refresh_decision`]: a test of what another caller can do then.
    static AFTER_REFRESH_DECISION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}
/// The first point at which another caller can run once `start` has decided
/// to start the refresh task: the decision and the task's registration are one
/// step under the write lock, so it is the end of that step. Runs the hook a
/// unit test set on this thread (`AFTER_REFRESH_DECISION`); does nothing
/// outside the unit tests.
#[cfg(test)]
fn after_refresh_decision() {
    if let Some(hook) = AFTER_REFRESH_DECISION.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}
#[cfg(not(test))]
#[inline(always)]
fn after_refresh_decision() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another `start` that runs as soon as it can after this one decided to
    /// start the refresh task leaves that task alone, and the one task stops
    /// with the last handle: none is left running, and refreshing tokens, for
    /// a client that is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn racing_starts_leave_one_refresh_task() {
        let dir = tempfile::tempdir().unwrap();
        let config = OAuthConfig {
            app_key: "k".repeat(32),
            app_secret: "s".repeat(16),
            token_store_kind: TokenStoreKind::File,
            tokens_file: dir.path().join("tokens.json"),
            // Nothing is listening: no request can leave the machine.
            token_url: "http://127.0.0.1:9/oauth/token".into(),
            capture_callback: false,
            auto_refresh: true,
            ..Default::default()
        };
        // Fresh for half an hour, so the refresh task has nothing to refresh.
        let fresh = TokenSet::new(
            "access".into(),
            "refresh".into(),
            "".into(),
            "Bearer".into(),
            1800,
            "".into(),
            Utc::now(),
        );
        FileTokenStore::new(config.tokens_file.clone())
            .save(&fresh)
            .unwrap();
        let manager = AuthManager::new(config).unwrap();
        // Every refresh task holds the manager's tokens.
        let tokens = Arc::downgrade(&manager.tokens);
        let other = manager.clone();
        let runtime = tokio::runtime::Handle::current();
        AFTER_REFRESH_DECISION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                std::thread::scope(|scope| scope.spawn(|| runtime.block_on(other.start())).join())
                    .unwrap()
                    .unwrap();
            }));
        });
        manager.start().await.unwrap();
        assert_eq!(
            Arc::strong_count(&manager.tokens),
            2,
            "the manager and one refresh task hold the tokens"
        );
        drop(manager);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while tokens.upgrade().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a refresh task outlived the manager");
    }

    fn config_with_creds(key_len: usize, secret_len: usize) -> OAuthConfig {
        OAuthConfig {
            app_key: "k".repeat(key_len),
            app_secret: "s".repeat(secret_len),
            callback_url: "https://127.0.0.1:8080".to_string(),
            // Avoid touching the real keychain/token files in unit tests
            token_store_kind: TokenStoreKind::File,
            tokens_file: std::env::temp_dir().join("schwab_auth_validation_test.json"),
            ..Default::default()
        }
    }

    /// A configured certificate and key (as `mkcert 127.0.0.1` writes them)
    /// replace the self-signed one; a half configuration or an empty file is
    /// refused with the file named.
    #[cfg(feature = "callback-server")]
    #[test]
    fn callback_server_uses_a_configured_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let issued = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let (cert_file, key_file) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
        std::fs::write(&cert_file, issued.cert.pem()).unwrap();
        std::fs::write(&key_file, issued.signing_key.serialize_pem()).unwrap();
        let mut config = config_with_creds(32, 16);

        let (chain, _) = callback_tls_identity(&config).unwrap();
        assert_ne!(
            chain[0].as_ref(),
            issued.cert.der().as_ref(),
            "generated when unset"
        );

        config.callback_cert_file = Some(cert_file.clone());
        assert!(
            AuthManager::new(config.clone()).is_err(),
            "a cert without a key"
        );
        config.callback_key_file = Some(key_file);
        assert!(AuthManager::new(config.clone()).is_ok());
        let (chain, _) = callback_tls_identity(&config).unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].as_ref(), issued.cert.der().as_ref());

        std::fs::write(&cert_file, "").unwrap();
        let error = callback_tls_identity(&config).unwrap_err().to_string();
        assert!(error.contains("cert.pem"), "{error}");
    }

    /// Schwab issues several credential length variants; since Schwabdev
    /// 3.0.4 the accepted rule is "both even-length, combined ≥ 32".
    #[test]
    fn credential_validation_matches_upstream_rule() {
        // Classic 32/16 pair
        assert!(AuthManager::new(config_with_creds(32, 16)).is_ok());
        // Newer longer variants
        assert!(AuthManager::new(config_with_creds(48, 64)).is_ok());
        // Unusual but even + combined ≥ 32 — accepted under the relaxed rule
        assert!(AuthManager::new(config_with_creds(28, 8)).is_ok());

        // Odd lengths rejected
        assert!(AuthManager::new(config_with_creds(31, 16)).is_err());
        assert!(AuthManager::new(config_with_creds(32, 15)).is_err());
        // Combined too short
        assert!(AuthManager::new(config_with_creds(16, 14)).is_err());
    }
}

#[cfg(test)]
mod callback_regressions {
    use super::*;
    #[tokio::test]
    async fn callback_state_is_required_expires_and_is_single_use() {
        let dir = tempfile::tempdir().unwrap();
        let manager = AuthManager::new(OAuthConfig {
            app_key: "k".repeat(32),
            app_secret: "s".repeat(16),
            token_store_kind: TokenStoreKind::File,
            tokens_file: dir.path().join("tokens.json"),
            capture_callback: false,
            auto_refresh: false,
            ..Default::default()
        })
        .unwrap();
        let (url, _) = manager.authorize().await.unwrap();
        let state = url::Url::parse(&url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        assert!(manager.consume_callback_state(None).is_err());
        assert!(manager.consume_callback_state(Some("wrong")).is_err());
        manager.consume_callback_state(Some(&state)).unwrap();
        assert!(manager.consume_callback_state(Some(&state)).is_err());
        *manager.oauth_state.write() = Some((
            state.clone(),
            std::time::Instant::now() - std::time::Duration::from_secs(301),
        ));
        assert!(manager.consume_callback_state(Some(&state)).is_err());
    }

    /// `expires_in` is read as a number or a numeric string, and the
    /// lifetime and type default to Schwab's when omitted.
    #[test]
    fn token_responses_are_read_leniently() {
        let lifetime =
            |body: &str| serde_json::from_str::<TokenResponse>(body).map(|t| t.expires_in);
        assert_eq!(
            lifetime(r#"{"access_token":"a","expires_in":1800}"#).unwrap(),
            1800
        );
        assert_eq!(
            lifetime(r#"{"access_token":"a","expires_in":"3600"}"#).unwrap(),
            3600
        );
        assert_eq!(lifetime(r#"{"access_token":"a"}"#).unwrap(), 1800);
        assert!(lifetime(r#"{"access_token":"a","expires_in":"soon"}"#).is_err());
        let defaults: TokenResponse = serde_json::from_str(r#"{"access_token":"a"}"#).unwrap();
        assert_eq!(defaults.token_type, "Bearer");
    }

    #[cfg(feature = "callback-server")]
    #[tokio::test]
    async fn auth_code_grant_does_not_retry_on_5xx() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let app = axum::Router::new().route(
            "/oauth/token",
            axum::routing::post(move || {
                let hits_srv = hits_srv.clone();
                async move {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let config = OAuthConfig {
            app_key: "k".repeat(32),
            app_secret: "s".repeat(16),
            token_url: format!("http://{addr}/oauth/token"),
            ..Default::default()
        };
        let client = reqwest::Client::new();
        let err = post_oauth_token_with_retry(
            &client,
            &config,
            &[("grant_type", "authorization_code"), ("code", "abc@")],
            OAuthGrant::AuthCode,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AuthError::OAuthFlow(_)));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        server.abort();
    }
}
