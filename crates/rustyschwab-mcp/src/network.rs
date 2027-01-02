//! The network transports: authenticate every request, then serve it as the
//! principal its credential names.
//!
//! One MCP dispatcher serves every principal. [`Credentials`] (turbomcp's
//! `HttpAuthenticator` seam, used by the Streamable HTTP and WebSocket
//! transports alike) checks the bearer token against the current policy:
//! a principal's short-lived static token by its SHA-256 digest, or an
//! issuer's JWT by its subject. It stamps the principal's name, the
//! credential's expiry and the policy generation into the request's
//! identity, and [`PrincipalRouter`] serves the request with that
//! principal's [`AuthorizedServer`], so a session or connection can never
//! act as anyone but the credential's principal.
//!
//! A policy reload ([`router_reloadable`]) swaps the principals and bumps
//! the generation: a credential authenticated under an earlier policy (an
//! open WebSocket, whose identity is fixed at the upgrade) is refused from
//! its next request, as is one past its expiry.
use crate::policy::{AuthorizedServer, PrincipalPolicy, digest, validate_policies};
use axum::Router;
use parking_lot::RwLock;
use serde_json::{Value, json};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use turbomcp::http::{Http, HttpConfig, WebSocketConfig};
use turbomcp::prelude::*;
use turbomcp::{AuthDecision, HttpAuthenticator, Identity, ProtocolVersion, VersionDispatcher};

/// The principals a network transport serves, replaced as a whole when the
/// policy reloads.
struct Registry {
    generation: u64,
    servers: Vec<AuthorizedServer>,
}

/// Replace the principals in `registry`, retiring every credential
/// authenticated under the previous policy.
fn replace(registry: &RwLock<Registry>, servers: Vec<AuthorizedServer>) {
    let mut registry = registry.write();
    registry.generation += 1;
    registry.servers = servers;
}

/// The current principals, shared by the authenticator and the router.
#[derive(Clone)]
pub struct Principals {
    registry: Arc<RwLock<Registry>>,
    identity: Option<Arc<crate::identity::JwtVerifier>>,
}

impl std::fmt::Debug for Principals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let registry = self.registry.read();
        f.debug_struct("Principals")
            .field("generation", &registry.generation)
            .field("principals", &registry.servers.len())
            .field("issuer_tokens", &self.identity.is_some())
            .finish()
    }
}

impl Principals {
    fn new(
        servers: Vec<AuthorizedServer>,
        identity: Option<Arc<crate::identity::JwtVerifier>>,
    ) -> Self {
        Self {
            registry: Arc::new(RwLock::new(Registry {
                generation: 0,
                servers,
            })),
            identity,
        }
    }

    /// The server of the principal named `name`, if the policy of
    /// `generation` is still the current one.
    fn server(&self, name: &str, generation: u64) -> Option<AuthorizedServer> {
        let registry = self.registry.read();
        (registry.generation == generation)
            .then(|| {
                registry
                    .servers
                    .iter()
                    .find(|s| s.principal.name == name)
                    .cloned()
            })
            .flatten()
    }

    /// The principal `token` authenticates, with the credential's expiry
    /// (Unix seconds) and the policy generation it was checked against.
    async fn authenticate(&self, token: &str) -> Option<(String, i64, u64)> {
        let now = jiff::Timestamp::now().as_second();
        if let Some(identity) = &self.identity {
            let claims = identity.verify(token).await.ok()?;
            let registry = self.registry.read();
            let server = registry
                .servers
                .iter()
                .find(|s| s.principal.identity_subject.as_deref() == Some(&claims.sub))?;
            return Some((
                server.principal.name.clone(),
                claims.exp as i64,
                registry.generation,
            ));
        }
        let hash = digest(token.as_bytes());
        let registry = self.registry.read();
        registry.servers.iter().find_map(|s| {
            let expires_at = s.principal.token_expires_at.filter(|at| *at > now)?;
            bool::from(
                s.principal
                    .token_sha256
                    .to_ascii_lowercase()
                    .as_bytes()
                    .ct_eq(hash.as_bytes()),
            )
            .then(|| (s.principal.name.clone(), expires_at, registry.generation))
        })
    }
}

/// The bearer-token check for both network transports.
#[derive(Debug, Clone)]
pub struct Credentials {
    principals: Principals,
}

impl Credentials {
    fn challenge(&self) -> AuthDecision {
        AuthDecision::challenge(
            401,
            self.principals
                .identity
                .as_ref()
                .map_or_else(|| "Bearer".into(), |id| id.challenge()),
        )
    }
}

impl HttpAuthenticator for Credentials {
    fn authenticate<'a>(
        &'a self,
        authorization: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AuthDecision> + Send + 'a>> {
        Box::pin(async move {
            let Some(token) = authorization
                .and_then(|header| header.strip_prefix("Bearer "))
                .filter(|token| (32..=16384).contains(&token.len()))
            else {
                return self.challenge();
            };
            match self.principals.authenticate(token).await {
                Some((name, expires_at, generation)) => {
                    AuthDecision::Allow(identity(name, expires_at, generation))
                }
                None => self.challenge(),
            }
        })
    }

    /// The issuer's RFC 9728 metadata with JWT credentials; static tokens
    /// have no authorization server to point at.
    fn resource_metadata(&self) -> Value {
        self.principals
            .identity
            .as_ref()
            .map_or_else(|| json!({}), |id| id.metadata())
    }
}

/// Where the authenticator records the policy generation it checked a
/// credential against, beside its expiry.
const GENERATION_CLAIM: &str = "io.rustyschwab/policyGeneration";

/// The identity of principal `name`, whose credential expires at
/// `expires_at` (Unix seconds) and was checked against policy `generation`.
fn identity(name: String, expires_at: i64, generation: u64) -> Identity {
    let mut claims = serde_json::Map::new();
    claims.insert("exp".into(), expires_at.into());
    claims.insert(GENERATION_CLAIM.into(), generation.into());
    Identity::bearer(name, claims)
}

/// Serves each request as the principal its credential names.
#[derive(Clone)]
pub struct PrincipalRouter {
    principals: Principals,
    info: Implementation,
    instructions: Option<String>,
    versions: &'static [ProtocolVersion],
}

impl std::fmt::Debug for PrincipalRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrincipalRouter")
            .field("principals", &self.principals)
            .finish_non_exhaustive()
    }
}

impl PrincipalRouter {
    /// The authenticated principal's server, or why the request may not be
    /// served: no identity (the transport always sets one), a credential
    /// past its expiry, or one authenticated under a replaced policy.
    fn select(&self, base: &RequestContext) -> McpResult<AuthorizedServer> {
        let identity = &base.identity;
        let refused = || McpError::authentication("Credential expired or revoked");
        let name = identity.subject().ok_or_else(refused)?;
        let expires_at = identity
            .claim("exp")
            .and_then(Value::as_i64)
            .ok_or_else(refused)?;
        let generation = identity
            .claim(GENERATION_CLAIM)
            .and_then(Value::as_u64)
            .ok_or_else(refused)?;
        if expires_at <= jiff::Timestamp::now().as_second() {
            return Err(refused());
        }
        self.principals.server(name, generation).ok_or_else(refused)
    }
}

impl McpServerCore for PrincipalRouter {
    fn server_info(&self) -> Implementation {
        self.info.clone()
    }
    fn supported_versions(&self) -> &'static [ProtocolVersion] {
        self.versions
    }
    fn instructions(&self) -> Option<String> {
        self.instructions.clone()
    }
}

impl WithTools for PrincipalRouter {
    async fn lookup_tool(
        &self,
        ctx: &ListToolsContext,
        name: String,
    ) -> McpResult<Option<Arc<neutral::Tool>>> {
        self.select(&ctx.base)?.lookup_tool(ctx, name).await
    }
    async fn list_tools(
        &self,
        ctx: &ListToolsContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        self.select(&ctx.base)?.list_tools(ctx, params).await
    }
    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        self.select(&ctx.base)?.call_tool(ctx, params).await
    }
}

impl WithResources for PrincipalRouter {
    async fn list_resources(
        &self,
        ctx: &ListResourcesContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        self.select(&ctx.base)?.list_resources(ctx, params).await
    }
    async fn read_resource(
        &self,
        ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        self.select(&ctx.base)?.read_resource(ctx, params).await
    }
}

impl WithPrompts for PrincipalRouter {
    async fn list_prompts(
        &self,
        ctx: &ListPromptsContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListPromptsResult> {
        self.select(&ctx.base)?.list_prompts(ctx, params).await
    }
    async fn get_prompt(
        &self,
        ctx: &GetPromptContext,
        params: neutral::GetPromptParams,
    ) -> McpResult<neutral::GetPromptResult> {
        self.select(&ctx.base)?.get_prompt(ctx, params).await
    }
}

/// The path the WebSocket transport accepts upgrades on: the bare
/// `ws://host:port` address.
pub const WEBSOCKET_PATH: &str = "/";

/// The calls one WebSocket connection may have in flight.
const WEBSOCKET_MAX_IN_FLIGHT: usize = 32;

/// Request body size limit applied explicitly to HTTP and WebSocket upgrades.
const HTTP_MAX_BODY_BYTES: usize = 1024 * 1024;

/// Maximum concurrent requests admitted across all clients.
const HTTP_MAX_IN_FLIGHT: usize = 256;

/// Maximum concurrent requests admitted per client.
const HTTP_MAX_IN_FLIGHT_PER_CLIENT: usize = 64;

/// Default `Host` allowlist when [`ALLOWED_HOSTS_ENV`] is unset.
const LOOPBACK_HOSTS: &[&str] = &["localhost", "127.0.0.1", "[::1]"];

/// Optional comma-separated list of allowed HTTP/WebSocket `Host` headers
/// (e.g. behind a TLS-terminating proxy with `SCHWAB_MCP_ALLOW_REMOTE=1`).
/// Defaults to loopback (`localhost`, `127.0.0.1`, `[::1]`).
pub const ALLOWED_HOSTS_ENV: &str = "SCHWAB_MCP_ALLOWED_HOSTS";

/// Parse a comma-separated `Host` allowlist, falling back to loopback when
/// empty or unset.
pub fn parse_allowed_hosts(raw: Option<&str>) -> Vec<String> {
    let parsed: Vec<String> = raw
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
        .collect();
    if parsed.is_empty() {
        LOOPBACK_HOSTS.iter().map(|&h| h.to_owned()).collect()
    } else {
        parsed
    }
}

/// The `Host` allowlist from [`ALLOWED_HOSTS_ENV`], defaulting to loopback.
pub fn allowed_hosts_from_env() -> Vec<String> {
    parse_allowed_hosts(std::env::var(ALLOWED_HOSTS_ENV).ok().as_deref())
}

/// Validate that `headers` carry a single loopback `Host` header and no
/// `Origin` header (protecting loopback-only HTTP endpoints such as the
/// authority and health listener from DNS rebinding and browser CSRF).
pub fn is_loopback_request(headers: &axum::http::HeaderMap) -> bool {
    if headers.contains_key(axum::http::header::ORIGIN) {
        return false;
    }
    let mut hosts = headers.get_all(axum::http::header::HOST).iter();
    let (Some(host), None) = (hosts.next(), hosts.next()) else {
        return false;
    };
    let Ok(host) = host.to_str() else {
        return false;
    };
    is_loopback_host(host)
}

fn is_loopback_host(raw: &str) -> bool {
    if raw.is_empty() || raw.contains(['@', '/', '\\', ' ', '\t']) {
        return false;
    }
    let host = if let Some(rest) = raw.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if !after.is_empty()
            && !after
                .strip_prefix(':')
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        addr
    } else if let Some((name, port)) = raw.rsplit_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        name
    } else {
        raw
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// What a network transport needs: the dispatcher over every principal and
/// the authenticator that names them.
#[derive(Debug, Clone)]
pub struct Network {
    pub dispatcher: VersionDispatcher<PrincipalRouter>,
    pub credentials: Arc<Credentials>,
    allowed_hosts: Vec<String>,
}

impl Network {
    /// Override the `Host` allowlist applied to HTTP and WebSocket requests.
    /// Defaults to loopback (`localhost`, `127.0.0.1`, `[::1]`).
    #[must_use]
    pub fn with_allowed_hosts(
        mut self,
        hosts: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let hosts: Vec<String> = hosts
            .into_iter()
            .map(Into::into)
            .map(|h| h.trim().to_owned())
            .filter(|h| !h.is_empty())
            .collect();
        self.allowed_hosts = if hosts.is_empty() {
            LOOPBACK_HOSTS.iter().map(|&h| h.to_owned()).collect()
        } else {
            hosts
        };
        self
    }

    fn http_config(&self) -> HttpConfig {
        // Explicit limits and Host pinning: `HostPolicy::Default` only pins
        // loopback when served via `Http::bind`/`Http::listener`, not when
        // mounted via `turbomcp::http::service(...)`. `HttpConfig::new()`
        // rejects any `Origin` header with 403 by default.
        let mut config = HttpConfig::new()
            .with_authenticator(self.credentials.clone())
            .with_max_body_bytes(HTTP_MAX_BODY_BYTES)
            .with_max_in_flight(HTTP_MAX_IN_FLIGHT)
            .with_max_in_flight_per_client(HTTP_MAX_IN_FLIGHT_PER_CLIENT);
        for host in &self.allowed_hosts {
            config = config.with_allowed_host(host);
        }
        config
    }

    /// The Streamable HTTP endpoint at `/mcp`, with RFC 9728 metadata at
    /// `/.well-known/oauth-protected-resource`. A request has two minutes
    /// to be admitted, authenticated and read, and to begin its response; a
    /// call still running after five seconds answers as an event stream,
    /// kept open until its result. A write already handed to its own task
    /// finishes whatever becomes of the request.
    pub fn http_router(&self) -> Router {
        Router::new().fallback_service(turbomcp::http::service(
            turbomcp::Server::new(self.dispatcher.clone()),
            self.http_config()
                .with_request_timeout(std::time::Duration::from_secs(120)),
        ))
    }

    /// Serve MCP over WebSocket at [`WEBSOCKET_PATH`] on `listener` until
    /// `shutdown` fires. The credential is checked before the upgrade (a
    /// bad one is answered `401`) and its principal re-checked on every
    /// request; the connection is closed when the credential expires, and
    /// browser origins and unlisted hosts are refused. Each connection is
    /// its own session for clients on the session-based revisions.
    ///
    /// WebSocket is a route on turbomcp's HTTP endpoint, so the listener
    /// also answers Streamable HTTP at `/mcp`, behind the same credential
    /// check.
    pub async fn serve_websocket(
        &self,
        listener: tokio::net::TcpListener,
        shutdown: turbomcp::CancellationToken,
    ) -> anyhow::Result<()> {
        turbomcp::Server::new(self.dispatcher.clone())
            // A semaphore per connection (the layer is applied to each
            // connection's service): as many calls in flight as a model
            // needs, not as many as a client could pile up. A call past the
            // limit queues for a slot; it is not refused.
            .layer(tower::limit::ConcurrencyLimitLayer::new(
                WEBSOCKET_MAX_IN_FLIGHT,
            ))
            .serve(
                Http::listener(listener).with_config(
                    self.http_config()
                        .with_request_timeout(std::time::Duration::from_secs(120))
                        .with_shutdown(shutdown)
                        .with_websocket(WebSocketConfig::new(WEBSOCKET_PATH)),
                ),
            )
            .await
            .map_err(|e| anyhow::anyhow!("WebSocket transport failed: {e}"))
    }
}

/// The network transports over `servers`, with no policy reload.
pub fn network(servers: Vec<AuthorizedServer>) -> Network {
    network_reloadable(servers, None, None)
}

/// The Streamable HTTP router over `servers`, with no policy reload.
pub fn router(servers: Vec<AuthorizedServer>) -> Router {
    network(servers).http_router()
}

/// The HTTP router of [`network_reloadable`].
pub fn router_reloadable(
    servers: Vec<AuthorizedServer>,
    identity: Option<Arc<crate::identity::JwtVerifier>>,
    policy_path: Option<std::path::PathBuf>,
) -> Router {
    network_reloadable(servers, identity, policy_path).http_router()
}

/// The network transports over `servers`, authenticating with `identity`'s
/// JWTs if given (else each principal's static token), and reloading the
/// principals when the policy file at `policy_path` changes.
pub fn network_reloadable(
    servers: Vec<AuthorizedServer>,
    identity: Option<Arc<crate::identity::JwtVerifier>>,
    policy_path: Option<std::path::PathBuf>,
) -> Network {
    // Reloaded principals share the first server's backend, switches,
    // approval notifier, stream, dead-man registry and call limit:
    // rebuilding a principal's server must not orphan the live stream or
    // its lease on the login's streamer slot, nor run a second dead-man
    // watcher beside the one it replaces.
    let shared = servers.first().map(|s| {
        (
            s.inner.backend().clone(),
            s.inner.switches(),
            s.inner.stream_hub(),
            s.approval_notifier().cloned(),
            s.liveness().clone(),
            s.active_attempts().clone(),
            s.call_timeout(),
        )
    });
    let initial_stream_owner = servers
        .iter()
        .find(|s| s.principal.owns_streaming())
        .map(|s| s.principal.name.clone());
    let (info, instructions, versions) = servers.first().map_or_else(
        || {
            (
                Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
                None,
                ProtocolVersion::SUPPORTED,
            )
        },
        |s| (s.server_info(), s.instructions(), s.supported_versions()),
    );
    let principals = Principals::new(servers, identity);
    if let (
        Some(path),
        Some((backend, switches, hub, notifier, liveness, active_attempts, call_timeout)),
    ) = (policy_path, shared)
    {
        let weak = Arc::downgrade(&principals.registry);
        let static_credentials = principals.identity.is_none();
        let initial = crate::read_config(&path).ok();
        tokio::spawn(async move {
            let mut previous = initial;
            let mut stream_owner = initial_stream_owner;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let Some(registry) = weak.upgrade() else {
                    break;
                };
                // Off the async workers: a slow or odd file must not stall
                // the server, and the same ownership checks as at startup.
                let read = path.clone();
                let current = tokio::task::spawn_blocking(move || crate::read_config(read).ok())
                    .await
                    .ok()
                    .flatten();
                if current == previous {
                    continue;
                }
                // An unreadable or invalid file revokes every principal until
                // the operator fixes it, matching the startup rules.
                let policies = current
                    .as_deref()
                    .and_then(|bytes| serde_json::from_slice::<Vec<PrincipalPolicy>>(bytes).ok())
                    .filter(|policies| validate_policies(policies, static_credentials).is_ok());
                let valid = policies.is_some();
                let policies = policies.unwrap_or_default();
                // Stop and clear the stream whenever nobody owns it OR the
                // owning principal changed, so the new owner never inherits
                // the previous owner's cached snapshots / ACCT_ACTIVITY events.
                let next_owner = policies
                    .iter()
                    .find(|p| p.owns_streaming())
                    .map(|p| p.name.clone());
                if next_owner != stream_owner {
                    hub.shutdown().await;
                    stream_owner = next_owner;
                }
                if valid {
                    let kept_names: std::collections::HashSet<String> =
                        policies.iter().map(|p| p.name.clone()).collect();
                    liveness.retire_missing(&kept_names);
                }
                let servers = policies
                    .into_iter()
                    .map(|policy| {
                        AuthorizedServer::with_stream_hub_and_liveness(
                            backend.clone(),
                            switches,
                            policy,
                            hub.clone(),
                            liveness.clone(),
                        )
                        .with_approval_notifier(notifier.clone())
                        .with_active_attempts(active_attempts.clone())
                        .with_call_timeout(call_timeout)
                    })
                    .collect();
                replace(&registry, servers);
                tracing::info!(valid, "MCP policy reloaded; earlier credentials revoked");
                previous = current;
            }
        });
    }
    let router = PrincipalRouter {
        principals: principals.clone(),
        info,
        instructions,
        versions,
    };
    Network {
        dispatcher: ServerBuilder::new(router)
            .with_tools()
            .with_resources()
            .with_prompts()
            .build(),
        credentials: Arc::new(Credentials { principals }),
        allowed_hosts: LOOPBACK_HOSTS.iter().map(|&h| h.to_owned()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, extract::Request, http::StatusCode};
    use tower::ServiceExt;

    /// A principal's server, with its token file and journal in `dir` so the
    /// test's directory removes them.
    fn server(
        dir: &tempfile::TempDir,
        name: &str,
        token: &str,
        tools: &[&str],
    ) -> AuthorizedServer {
        let client = rustyschwab::SchwabClient::new(
            rustyschwab::config::ConfigBuilder::new()
                .oauth(rustyschwab::OAuthConfig {
                    app_key: "k".repeat(32),
                    app_secret: "s".repeat(16),
                    token_store_kind: rustyschwab::auth::TokenStoreKind::File,
                    tokens_file: dir
                        .path()
                        .join(format!("{name}-{}.json", uuid::Uuid::new_v4())),
                    ..Default::default()
                })
                .streaming(None)
                .build()
                .unwrap(),
        )
        .unwrap();
        let policy: PrincipalPolicy = serde_json::from_value(
            serde_json::json!({"name":name,"token_sha256":digest(token.as_bytes()),"token_expires_at":jiff::Timestamp::now().as_second()+3600,"tools":tools}),
        )
        .unwrap();
        AuthorizedServer::new(
            crate::backend::Backend::Live(Arc::new(client)),
            crate::server::Switches::default(),
            policy,
        )
    }

    fn post(token: Option<&str>, body: Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", "127.0.0.1")
            .extension(axum::extract::ConnectInfo(
                "127.0.0.1:32123".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", body["method"].as_str().unwrap_or_default());
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        builder.body(Body::from(body.to_string())).unwrap()
    }

    fn list_tools() -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{
            "_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28",
                "io.modelcontextprotocol/clientInfo":{"name":"audit","version":"1"},
                "io.modelcontextprotocol/clientCapabilities":{}}}})
    }

    async fn tool_names(app: &Router, token: &str) -> Vec<String> {
        let response = app
            .clone()
            .oneshot(post(Some(token), list_tools()))
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        assert!(
            status.is_success(),
            "{status}: {}",
            String::from_utf8_lossy(&bytes)
        );
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        body["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("{body}"))
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn every_network_request_requires_a_valid_bearer_token() {
        let dir = tempfile::tempdir().unwrap();
        let token = "a".repeat(32);
        let app = router(vec![server(&dir, "A", &token, &["get_quote"])]);
        for bearer in [
            None,
            Some("wrong"),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        ] {
            let response = app
                .clone()
                .oneshot(post(bearer, list_tools()))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        assert_eq!(tool_names(&app, &token).await, ["get_quote"]);
    }

    /// Each request is served as its own credential's principal, whatever
    /// session or connection it arrives on.
    #[tokio::test]
    async fn principals_have_distinct_tool_inventories() {
        let dir = tempfile::tempdir().unwrap();
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        let app = router(vec![
            server(&dir, "A", &a, &["get_quote"]),
            server(&dir, "B", &b, &["get_account"]),
        ]);
        assert_eq!(tool_names(&app, &a).await, ["get_quote"]);
        assert_eq!(tool_names(&app, &b).await, ["get_account"]);
    }

    /// A `2025-11-25` session belongs to the principal that opened it:
    /// another principal presenting its id is told there is no such
    /// session, and is never served as the first.
    #[tokio::test]
    async fn a_session_cannot_cross_principals() {
        let dir = tempfile::tempdir().unwrap();
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        let app = router(vec![
            server(&dir, "A", &a, &["get_quote"]),
            server(&dir, "B", &b, &["get_account"]),
        ]);
        let send = async |token: &str, session: Option<&str>, body: Value| {
            let mut request = post(Some(token), body);
            let headers = request.headers_mut();
            headers.remove("mcp-method");
            headers.insert("mcp-protocol-version", "2025-11-25".parse().unwrap());
            if let Some(session) = session {
                headers.insert("mcp-session-id", session.parse().unwrap());
            }
            app.clone().oneshot(request).await.unwrap()
        };
        let opened = send(
            &a,
            None,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"audit","version":"1"}}}),
        )
        .await;
        assert_eq!(opened.status(), StatusCode::OK);
        let session = opened.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let ready = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        let accepted = send(&a, Some(&session), ready).await;
        assert_eq!(accepted.status(), StatusCode::ACCEPTED);

        let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
        let own = send(&a, Some(&session), list.clone()).await;
        assert_eq!(own.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(own.into_body(), 1 << 20)
            .await
            .unwrap();
        let listed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            listed["result"]["tools"][0]["name"], "get_quote",
            "{listed}"
        );

        let borrowed = send(&b, Some(&session), list.clone()).await;
        assert_eq!(borrowed.status(), StatusCode::NOT_FOUND);

        // With neither a session nor the stateless envelope there is no
        // revision to answer in: a bad request, not an error in a `200`.
        let neither = send(&a, None, list).await;
        assert_eq!(neither.status(), StatusCode::BAD_REQUEST);
    }

    /// A credential checked under a replaced policy is refused, even for a
    /// principal the new policy keeps; one presented afresh is served.
    #[tokio::test]
    async fn a_reload_revokes_earlier_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let token = "a".repeat(32);
        let network = network(vec![server(&dir, "A", &token, &["get_quote"])]);
        let principals = network.credentials.principals.clone();
        let router = PrincipalRouter {
            principals: principals.clone(),
            info: Implementation::new("rustyschwab-mcp", "test"),
            instructions: None,
            versions: ProtocolVersion::SUPPORTED,
        };
        let (name, expires_at, generation) = principals.authenticate(&token).await.unwrap();
        let base = RequestContext::default().with_identity(identity(name, expires_at, generation));
        assert!(router.select(&base).is_ok());
        replace(
            &principals.registry,
            vec![server(&dir, "A", &token, &["get_quote"])],
        );
        assert!(
            router.select(&base).is_err(),
            "the old generation is revoked"
        );
        let app = network.http_router();
        assert_eq!(tool_names(&app, &token).await, ["get_quote"]);
    }

    /// The WebSocket transport checks the credential before the upgrade
    /// and answers a bad one `401`, accepts the upgrade at its one path,
    /// and serves the connection as the credential's principal.
    #[tokio::test]
    async fn the_websocket_upgrade_requires_a_valid_bearer_token() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{Error, Message, client::IntoClientRequest};
        let dir = tempfile::tempdir().unwrap();
        let token = "a".repeat(32);
        let network = network(vec![server(&dir, "A", &token, &["get_quote"])]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = turbomcp::CancellationToken::new();
        let stopped = stop.clone();
        let serving = tokio::spawn(async move { network.serve_websocket(listener, stopped).await });

        let upgrade = |path: &str, bearer: Option<&str>| {
            let mut request = format!("ws://{address}{path}")
                .into_client_request()
                .unwrap();
            if let Some(bearer) = bearer {
                request
                    .headers_mut()
                    .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
            }
            tokio_tungstenite::connect_async(request)
        };
        for (path, bearer, status) in [
            (WEBSOCKET_PATH, None, StatusCode::UNAUTHORIZED),
            (
                WEBSOCKET_PATH,
                Some("b".repeat(32)),
                StatusCode::UNAUTHORIZED,
            ),
            ("/elsewhere", Some(token.clone()), StatusCode::NOT_FOUND),
        ] {
            match upgrade(path, bearer.as_deref()).await {
                Err(Error::Http(refusal)) => assert_eq!(refusal.status(), status, "{path}"),
                other => panic!("{path}: expected a refusal, got {other:?}"),
            }
        }

        let (mut socket, _) = upgrade(WEBSOCKET_PATH, Some(&token)).await.unwrap();
        socket
            .send(Message::text(list_tools().to_string()))
            .await
            .unwrap();
        let listed: Value = loop {
            match socket.next().await.unwrap().unwrap() {
                Message::Text(text) => break serde_json::from_str(&text).unwrap(),
                _ => continue,
            }
        };
        assert_eq!(
            listed["result"]["tools"][0]["name"], "get_quote",
            "{listed}"
        );

        // The same listener answers Streamable HTTP, behind the same check.
        let http = reqwest::Client::new();
        let call = |bearer: Option<&str>| {
            let mut request = http
                .post(format!("http://{address}/mcp"))
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2026-07-28")
                .header("mcp-method", "tools/list")
                .json(&list_tools());
            if let Some(bearer) = bearer {
                request = request.bearer_auth(bearer);
            }
            request.send()
        };
        let refused = call(None).await.unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        let listed: Value = call(Some(&token)).await.unwrap().json().await.unwrap();
        assert_eq!(
            listed["result"]["tools"][0]["name"], "get_quote",
            "{listed}"
        );

        drop(socket);
        stop.cancel();
        serving.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn policy_reload_revokes_credentials_without_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let server = server(&dir, "A", &"a".repeat(32), &["get_quote"]);
        std::fs::write(
            &path,
            serde_json::to_vec(&vec![&*server.principal]).unwrap(),
        )
        .unwrap();
        let app = router_reloadable(vec![server], None, Some(path.clone()));
        std::fs::write(&path, "malformed policy").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
        let response = app
            .oneshot(post(Some(&"a".repeat(32)), list_tools()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn allowed_hosts_parser_defaults_to_loopback() {
        assert_eq!(
            parse_allowed_hosts(None),
            vec!["localhost", "127.0.0.1", "[::1]"]
        );
        assert_eq!(
            parse_allowed_hosts(Some("  ,  ")),
            vec!["localhost", "127.0.0.1", "[::1]"]
        );
        assert_eq!(
            parse_allowed_hosts(Some("mcp.example.com, localhost:8765")),
            vec!["mcp.example.com", "localhost:8765"]
        );
    }

    #[tokio::test]
    async fn http_rejects_foreign_origin_and_foreign_host_with_403() {
        let dir = tempfile::tempdir().unwrap();
        let token = "a".repeat(32);
        let app = router(vec![server(&dir, "A", &token, &["get_quote"])]);

        let mut evil_origin = post(Some(&token), list_tools());
        evil_origin
            .headers_mut()
            .insert("origin", "https://evil.example".parse().unwrap());
        let res = app.clone().oneshot(evil_origin).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        let mut evil_host = post(Some(&token), list_tools());
        evil_host
            .headers_mut()
            .insert("host", "evil.example".parse().unwrap());
        let res = app.clone().oneshot(evil_host).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        let mut missing_host = post(Some(&token), list_tools());
        missing_host.headers_mut().remove("host");
        let res = app.clone().oneshot(missing_host).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn websocket_rejects_foreign_origin_and_foreign_host_with_403() {
        use tokio_tungstenite::tungstenite::{Error, client::IntoClientRequest};
        let dir = tempfile::tempdir().unwrap();
        let token = "a".repeat(32);
        let net = network(vec![server(&dir, "A", &token, &["get_quote"])]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = turbomcp::CancellationToken::new();
        let stopped = stop.clone();
        let serving = tokio::spawn(async move { net.serve_websocket(listener, stopped).await });

        let mut origin_req = format!("ws://{address}{WEBSOCKET_PATH}")
            .into_client_request()
            .unwrap();
        origin_req
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        origin_req
            .headers_mut()
            .insert("origin", "https://evil.example".parse().unwrap());
        match tokio_tungstenite::connect_async(origin_req).await {
            Err(Error::Http(refusal)) => assert_eq!(refusal.status(), StatusCode::FORBIDDEN),
            other => panic!("expected 403 for foreign origin, got {other:?}"),
        }

        let mut host_req = format!("ws://{address}{WEBSOCKET_PATH}")
            .into_client_request()
            .unwrap();
        host_req
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        host_req
            .headers_mut()
            .insert("host", "evil.example".parse().unwrap());
        match tokio_tungstenite::connect_async(host_req).await {
            Err(Error::Http(refusal)) => assert_eq!(refusal.status(), StatusCode::FORBIDDEN),
            other => panic!("expected 403 for foreign host, got {other:?}"),
        }

        stop.cancel();
        serving.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn policy_reload_changing_streaming_owner_clears_stream_hub() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let a = server(&dir, "A", &"a".repeat(32), &["stream_snapshot"]);
        let b_policy: PrincipalPolicy = serde_json::from_value(serde_json::json!({
            "name": "B",
            "token_sha256": digest("b".repeat(32).as_bytes()),
            "token_expires_at": jiff::Timestamp::now().as_second() + 3600,
            "tools": ["stream_snapshot"],
        }))
        .unwrap();
        let hub = a.inner.stream_hub();
        let now = jiff::Timestamp::now().as_millisecond();
        hub.cache()
            .update_status(rustyschwab_types::streaming::StreamStatus {
                ready: true,
                generation: 1,
                lost_messages: 0,
                ..Default::default()
            });
        assert!(hub.cache().apply_baseline(
            1,
            "LEVELONE_EQUITIES",
            "AAPL",
            json!({"quote": {"bidPrice": 100.0, "askPrice": 101.0, "quoteTime": now}})
        ));
        hub.cache()
            .record_test_event(json!({"seq": 1, "messageType": "OrderFill"}));
        assert!(!hub.cache().snapshot("LEVELONE_EQUITIES", None).is_empty());
        assert_eq!(hub.cache().events()["events"].as_array().unwrap().len(), 1);

        std::fs::write(&path, serde_json::to_vec(&vec![&*a.principal]).unwrap()).unwrap();
        let _app = router_reloadable(vec![a], None, Some(path.clone()));
        std::fs::write(&path, serde_json::to_vec(&vec![&b_policy]).unwrap()).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
        assert!(
            hub.cache().snapshot("LEVELONE_EQUITIES", None).is_empty(),
            "cache must be cleared when streaming owner changes"
        );
        assert!(
            hub.cache().events()["events"]
                .as_array()
                .unwrap()
                .is_empty(),
            "events must be cleared when streaming owner changes"
        );
    }

    #[test]
    fn loopback_request_guard_checks_host_and_rejects_origin() {
        use axum::http::{HeaderMap, header};
        let req = |host: Option<&str>, origin: Option<&str>| {
            let mut h = HeaderMap::new();
            if let Some(host) = host {
                h.insert(header::HOST, host.parse().unwrap());
            }
            if let Some(origin) = origin {
                h.insert(header::ORIGIN, origin.parse().unwrap());
            }
            h
        };
        assert!(is_loopback_request(&req(Some("127.0.0.1:8766"), None)));
        assert!(is_loopback_request(&req(Some("localhost:8766"), None)));
        assert!(is_loopback_request(&req(Some("[::1]:8766"), None)));
        assert!(is_loopback_request(&req(Some("[::1]"), None)));
        assert!(!is_loopback_request(&req(None, None)));
        assert!(!is_loopback_request(&req(Some("evil.example"), None)));
        assert!(!is_loopback_request(&req(
            Some("127.0.0.1@evil.example"),
            None
        )));
        assert!(!is_loopback_request(&req(
            Some("127.0.0.1:8766"),
            Some("https://evil.example")
        )));
        assert!(!is_loopback_request(&req(
            Some("127.0.0.1:8766"),
            Some("http://127.0.0.1:3000")
        )));
    }

    #[tokio::test]
    async fn invalid_policy_reload_revokes_credentials_without_retiring_beacons() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let policy: PrincipalPolicy = serde_json::from_value(serde_json::json!({
            "name": "trader",
            "token_sha256": digest("a".repeat(32).as_bytes()),
            "token_expires_at": jiff::Timestamp::now().as_second() + 3600,
            "tools": ["place_order"],
            "accounts": ["A"],
            "max_quantity": "10",
            "max_notional": "1000",
            "price_collar_bps": 500,
            "dead_man_secs": 60
        }))
        .unwrap();
        let client = rustyschwab::SchwabClient::new(
            rustyschwab::config::ConfigBuilder::new()
                .oauth(rustyschwab::OAuthConfig {
                    app_key: "k".repeat(32),
                    app_secret: "s".repeat(16),
                    token_store_kind: rustyschwab::auth::TokenStoreKind::File,
                    tokens_file: dir.path().join("tokens.json"),
                    ..Default::default()
                })
                .streaming(None)
                .build()
                .unwrap(),
        )
        .unwrap();
        let liveness = crate::dead_man::Liveness::default();
        let srv = AuthorizedServer::with_stream_hub_and_liveness(
            crate::backend::Backend::Live(Arc::new(client)),
            crate::server::Switches::default(),
            policy,
            crate::server::StreamHub::new(),
            liveness.clone(),
        );
        // Hold a clone representing an in-flight request so the `Weak<Beacon>` stays
        // alive across `replace(&registry, vec![])`, proving `retire_missing` did not fire.
        let _held = srv.clone();
        std::fs::write(&path, serde_json::to_vec(&vec![&*srv.principal]).unwrap()).unwrap();
        let net = network_reloadable(vec![srv], None, Some(path.clone()));
        let app = net.http_router();
        std::fs::write(&path, "not valid json").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
        // Credentials are revoked.
        let response = app
            .oneshot(post(Some(&"a".repeat(32)), list_tools()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        // Dead-man beacon must NOT have been retired by invalid reload.
        assert!(
            net.credentials
                .principals
                .registry
                .read()
                .servers
                .is_empty()
        );
        assert_eq!(
            liveness.armed_count_for_test(),
            1,
            "invalid reload must not call retire_missing"
        );
    }
}
