//! WebSocket transport using tokio-tungstenite.

use crate::error::{Error, Result, StreamError};
use tokio::net::TcpStream;
#[cfg(any(feature = "rustls", feature = "native-tls"))]
use tokio_tungstenite::{Connector, connect_async_tls_with_config};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, info};
use url::Url;

pub type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone, Debug)]
pub struct WebSocketTransport {
    url: Url,
}

impl WebSocketTransport {
    pub fn new(url: impl Into<String>) -> Result<Self> {
        let raw = url.into();
        crate::config::SchwabConfig::validate_url_domain(&raw, "websocket_url")?;
        let url =
            Url::parse(&raw).map_err(|e| Error::Config(format!("Invalid WebSocket URL: {}", e)))?;

        if !matches!(url.scheme(), "ws" | "wss") {
            return Err(Error::Config(
                "WebSocket URL must use ws:// or wss:// scheme".to_string(),
            ));
        }

        Ok(Self { url })
    }

    pub async fn connect(&self) -> Result<WsStream> {
        debug!("Connecting to WebSocket at {}", self.url);

        let (ws_stream, response) = handshake(&self.url)
            .await?
            .map_err(|e| Error::Stream(StreamError::ConnectionFailed(e.to_string())))?;

        info!("WebSocket connected with status: {}", response.status());

        Ok(ws_stream)
    }
}

type Handshake = std::result::Result<
    (
        WsStream,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    tokio_tungstenite::tungstenite::Error,
>;

#[cfg(any(feature = "rustls", feature = "native-tls"))]
async fn handshake(url: &Url) -> Result<Handshake> {
    let connector = if url.scheme() == "wss" {
        tls_connector().await?
    } else {
        Some(Connector::Plain)
    };
    Ok(connect_async_tls_with_config(url.as_str(), Some(limits()), true, connector).await)
}

/// Without a TLS feature only `ws://` can connect; Schwab's streamer is
/// `wss://`, so say which features provide it.
#[cfg(not(any(feature = "rustls", feature = "native-tls")))]
async fn handshake(url: &Url) -> Result<Handshake> {
    if url.scheme() == "wss" {
        return Err(Error::Config(
            "wss:// needs the `rustls` or `native-tls` feature of rustyschwab".into(),
        ));
    }
    Ok(tokio_tungstenite::connect_async_with_config(url.as_str(), Some(limits()), true).await)
}

/// Largest streamer message or frame accepted. Schwab's frames (books
/// included) are kilobytes; the bound is set here rather than inherited from
/// tungstenite's defaults so a corrupt or hostile peer cannot grow it.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

fn limits() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES))
}

/// The TLS connector for `wss://`, matching the HTTP client's backend.
///
/// With rustls, the configuration is built here. The crypto provider is named
/// (aws-lc-rs, whose defaults include post-quantum key exchange) so the
/// choice never depends on which rustls features other crates switch on or
/// on a process default, and the certificate verifier is the operating
/// system's, as for reqwest's rustls backend. With native-tls (which wins when both
/// features are on, as in reqwest), tungstenite builds the platform connector
/// itself.
#[cfg(all(feature = "rustls", not(feature = "native-tls")))]
async fn tls_connector() -> Result<Option<Connector>> {
    static CONFIG: tokio::sync::OnceCell<std::sync::Arc<rustls::ClientConfig>> =
        tokio::sync::OnceCell::const_new();
    let config = CONFIG
        .get_or_try_init(|| async {
            tokio::task::spawn_blocking(|| {
                use rustls_platform_verifier::BuilderVerifierExt;
                let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
                let config = rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .and_then(|builder| builder.with_platform_verifier())
                    .map_err(|e| Error::Config(format!("WebSocket TLS configuration: {e}")))?
                    .with_no_client_auth();
                Ok::<_, Error>(std::sync::Arc::new(config))
            })
            .await
            .map_err(|e| Error::Config(format!("WebSocket TLS init task failed: {e}")))?
        })
        .await?;
    Ok(Some(Connector::Rustls(config.clone())))
}

#[cfg(feature = "native-tls")]
async fn tls_connector() -> Result<Option<Connector>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_transport_enforces_exact_scheme_and_domain() {
        assert!(WebSocketTransport::new("wss://streamer-api.schwab.com/ws").is_ok());
        assert!(WebSocketTransport::new("ws://127.0.0.1:8080/ws").is_ok());
        assert!(WebSocketTransport::new("wsx://127.0.0.1:8080/ws").is_err());
        assert!(WebSocketTransport::new("wss://evil.example.com/ws").is_err());
    }
}
