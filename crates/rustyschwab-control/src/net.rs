//! Transport-agnostic HTTP `Host` allowlist and loopback validation helpers.

/// Default `Host` allowlist when [`ALLOWED_HOSTS_ENV`] is unset.
pub const LOOPBACK_HOSTS: &[&str] = &["localhost", "127.0.0.1", "[::1]"];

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

/// Whether `raw` is a syntactically valid loopback `Host` header value
/// (`localhost`, IPv4 loopback, or bracketed IPv6 loopback, with an optional
/// numeric port).
pub fn is_loopback_host(raw: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_allowed_hosts_falls_back_to_loopback() {
        assert_eq!(
            parse_allowed_hosts(None),
            vec!["localhost", "127.0.0.1", "[::1]"]
        );
        assert_eq!(
            parse_allowed_hosts(Some(" ,  ")),
            vec!["localhost", "127.0.0.1", "[::1]"]
        );
        assert_eq!(
            parse_allowed_hosts(Some("mcp.example.com, localhost:8080")),
            vec!["mcp.example.com", "localhost:8080"]
        );
    }

    #[test]
    fn is_loopback_host_accepts_loopback_and_rejects_spoofs() {
        for ok in [
            "localhost",
            "LOCALHOST:8080",
            "127.0.0.1",
            "127.0.0.2:9000",
            "[::1]",
            "[::1]:8443",
        ] {
            assert!(is_loopback_host(ok), "expected loopback: {ok}");
        }
        for bad in [
            "",
            "example.com",
            "localhost@evil.com",
            "127.0.0.1/path",
            "127.0.0.1:abc",
            "127.0.0.1:",
            "[::1]:",
            "::1",
            "[::1]evil",
        ] {
            assert!(!is_loopback_host(bad), "expected non-loopback: {bad}");
        }
    }
}
