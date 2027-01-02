//! HTTP Authorization header utilities
//!
//! Provides functions to create properly formatted authorization headers
//! for different authentication schemes (Bearer, Basic).

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};

/// Create a Bearer token authorization header value
///
/// # Arguments
/// * `access_token` - The OAuth2 access token
///
/// # Returns
/// The complete header value ready to use with `Authorization` header
///
/// # Example
/// ```
/// use rustyschwab::auth::create_bearer_header;
///
/// let header = create_bearer_header("my_token");
/// assert_eq!(header, "Bearer my_token");
/// ```
pub fn create_bearer_header(access_token: &str) -> String {
    format!("Bearer {}", access_token)
}

/// Create a Basic authentication header value
///
/// Encodes credentials in the format required by HTTP Basic Authentication (RFC 7617).
/// The credentials are combined as "username:password" and base64-encoded.
///
/// # Arguments
/// * `app_key` - The application key (username)
/// * `app_secret` - The application secret (password)
///
/// # Returns
/// The complete header value ready to use with `Authorization` header
///
/// # Example
/// ```
/// use rustyschwab::auth::create_basic_header;
///
/// let header = create_basic_header("my_app_key", "my_secret");
/// assert_eq!(header, "Basic bXlfYXBwX2tleTpteV9zZWNyZXQ=");
/// ```
pub(crate) fn create_basic_header_zeroizing(
    app_key: &str,
    app_secret: &str,
) -> zeroize::Zeroizing<String> {
    let mut auth_string =
        zeroize::Zeroizing::new(String::with_capacity(app_key.len() + 1 + app_secret.len()));
    auth_string.push_str(app_key);
    auth_string.push(':');
    auth_string.push_str(app_secret);
    let encoded_len = auth_string.len().div_ceil(3) * 4;
    let mut header = zeroize::Zeroizing::new(String::with_capacity(6 + encoded_len));
    header.push_str("Basic ");
    BASE64.encode_string(auth_string.as_bytes(), &mut header);
    header
}

pub fn create_basic_header(app_key: &str, app_secret: &str) -> String {
    let mut header = create_basic_header_zeroizing(app_key, app_secret);
    std::mem::take(&mut *header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_bearer_header() {
        let header = create_bearer_header("test_token");
        assert_eq!(header, "Bearer test_token");
    }

    #[test]
    fn test_create_bearer_header_with_special_chars() {
        let header = create_bearer_header("token.with.dots");
        assert_eq!(header, "Bearer token.with.dots");
    }

    #[test]
    fn test_create_basic_header() {
        let header = create_basic_header("user", "pass");
        // "user:pass" base64 encoded is "dXNlcjpwYXNz"
        assert_eq!(header, "Basic dXNlcjpwYXNz");
    }

    #[test]
    fn test_create_basic_header_with_special_chars() {
        let header = create_basic_header("user@domain", "pass:word");
        // Verify it's properly base64 encoded
        assert!(header.starts_with("Basic "));
        assert!(header.len() > 6);
    }

    #[test]
    fn test_create_basic_header_zeroizing_matches_public_header() {
        let zeroized = create_basic_header_zeroizing("user@domain", "pass:word");
        assert_eq!(
            zeroized.as_str(),
            create_basic_header("user@domain", "pass:word")
        );
    }
}
