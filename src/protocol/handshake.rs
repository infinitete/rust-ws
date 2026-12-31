//! WebSocket handshake implementation (RFC 6455).
//!
//! This module handles the HTTP Upgrade mechanism for establishing WebSocket connections.

use std::collections::HashMap;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use sha1::{Digest, Sha1};
use subtle::ConstantTimeEq;
#[cfg(feature = "async-tokio")]
use tokio::io::AsyncBufReadExt;

use crate::error::{Error, Result};

#[cfg(feature = "async-tokio")]
const INITIAL_HTTP_BUFFER_CAPACITY: usize = 1024;

const HEADER_HOST: &str = "host";
const HEADER_UPGRADE: &str = "upgrade";
const HEADER_CONNECTION: &str = "connection";
const HEADER_ORIGIN: &str = "origin";
const HEADER_SEC_WEBSOCKET_KEY: &str = "sec-websocket-key";
const HEADER_SEC_WEBSOCKET_VERSION: &str = "sec-websocket-version";
const HEADER_SEC_WEBSOCKET_ACCEPT: &str = "sec-websocket-accept";
const HEADER_SEC_WEBSOCKET_PROTOCOL: &str = "sec-websocket-protocol";
const HEADER_SEC_WEBSOCKET_EXTENSIONS: &str = "sec-websocket-extensions";

const REQUEST_SECURITY_HEADERS: [&str; 8] = [
    HEADER_HOST,
    HEADER_UPGRADE,
    HEADER_CONNECTION,
    HEADER_SEC_WEBSOCKET_KEY,
    HEADER_SEC_WEBSOCKET_VERSION,
    HEADER_ORIGIN,
    HEADER_SEC_WEBSOCKET_PROTOCOL,
    HEADER_SEC_WEBSOCKET_EXTENSIONS,
];

const RESPONSE_SECURITY_HEADERS: [&str; 5] = [
    HEADER_UPGRADE,
    HEADER_CONNECTION,
    HEADER_SEC_WEBSOCKET_ACCEPT,
    HEADER_SEC_WEBSOCKET_PROTOCOL,
    HEADER_SEC_WEBSOCKET_EXTENSIONS,
];

/// Find where a `\r\n\r\n` terminator finishes in `chunk`, considering up to
/// three bytes carried over from prior reads in `prev_tail`.
///
/// Returns the number of bytes to consume from `chunk`, including the terminator.
#[cfg(feature = "async-tokio")]
fn find_http_terminator_end(prev_tail: &[u8], chunk: &[u8]) -> Option<usize> {
    const TERMINATOR: &[u8; 4] = b"\r\n\r\n";
    let tail_len = prev_tail.len().min(TERMINATOR.len() - 1);
    let tail = &prev_tail[prev_tail.len() - tail_len..];

    // A terminator may start in the carried-over bytes and finish in `chunk`.
    for start in 0..tail.len() {
        let from_tail = tail.len() - start;
        let from_chunk = TERMINATOR.len() - from_tail;
        if chunk.len() < from_chunk {
            continue;
        }
        let mut candidate = [0u8; 4];
        candidate[..from_tail].copy_from_slice(&tail[start..]);
        candidate[from_tail..].copy_from_slice(&chunk[..from_chunk]);
        if &candidate == TERMINATOR {
            return Some(from_chunk);
        }
    }

    chunk
        .windows(TERMINATOR.len())
        .position(|window| window == TERMINATOR)
        .map(|start| start + TERMINATOR.len())
}

/// Read a complete HTTP header block (up to and including `\r\n\r\n`) from an
/// async buffered reader without exceeding `max_size` bytes.
#[cfg(feature = "async-tokio")]
async fn read_bounded_http<R>(reader: &mut R, max_size: usize) -> Result<Vec<u8>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut buf = Vec::with_capacity(max_size.min(INITIAL_HTTP_BUFFER_CAPACITY));

    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Err(Error::InvalidHandshake(
                "Connection closed before handshake completed".into(),
            ));
        }

        let prev_len = buf.len();
        let remaining_budget = max_size.saturating_sub(prev_len);
        // Read one sentinel byte past the limit so a terminator ending at
        // max_size + 1 is detected and reported as too large.
        let take = chunk.len().min(remaining_budget.saturating_add(1));
        let candidate = &chunk[..take];
        let tail_start = prev_len.saturating_sub(3);

        if let Some(chunk_consumed) = find_http_terminator_end(&buf[tail_start..], candidate) {
            let end = prev_len + chunk_consumed;
            if end > max_size {
                return Err(Error::HandshakeTooLarge {
                    size: end,
                    max: max_size,
                });
            }
            buf.extend_from_slice(&candidate[..chunk_consumed]);
            reader.consume(chunk_consumed);
            return Ok(buf);
        }

        let new_len = prev_len + take;
        if new_len > max_size {
            return Err(Error::HandshakeTooLarge {
                size: new_len,
                max: max_size,
            });
        }
        buf.extend_from_slice(candidate);
        reader.consume(take);
    }
}

/// The WebSocket GUID used in the Sec-WebSocket-Accept calculation (RFC 6455).
pub const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Check whether a byte is a valid HTTP token character (RFC 9110 `tchar`).
fn is_token_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
    ) || byte.is_ascii_alphanumeric()
}

fn is_valid_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(is_token_byte)
}

#[inline]
fn trim_ows(value: &str) -> &str {
    value.trim_matches(|c| c == ' ' || c == '\t')
}

/// Parse a comma-separated header value into trimmed entries.
///
/// Returns `None` if any entry fails `is_valid`.
fn parse_comma_separated(value: &str, is_valid: impl Fn(&str) -> bool) -> Option<Vec<String>> {
    let mut values = Vec::new();
    for raw_item in value.split(',') {
        let item = trim_ows(raw_item);
        if !is_valid(item) {
            return None;
        }
        values.push(item.to_string());
    }
    Some(values)
}

/// Parse a canonical decimal Sec-WebSocket-Version value.
fn parse_version(value: &str) -> Result<u8> {
    let canonical = !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
        && (value.len() == 1 || !value.starts_with('0'));
    if !canonical {
        return Err(Error::InvalidHandshake(format!(
            "Invalid version: {}",
            value
        )));
    }
    value
        .parse::<u8>()
        .map_err(|_| Error::InvalidHandshake(format!("Invalid version: {}", value)))
}

/// Validate that every line ending in an HTTP header block is CRLF.
///
/// Rejects bare LF, bare CR, and messages missing the empty line terminating
/// the header block. Does not allocate.
fn validate_http_line_endings(text: &str) -> Result<()> {
    let bytes = text.as_bytes();
    let mut terminator_found = false;
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                if i + 1 >= bytes.len() || bytes[i + 1] != b'\n' {
                    return Err(Error::InvalidHandshake(
                        "Invalid line ending: expected CRLF".into(),
                    ));
                }
                if i + 3 < bytes.len() && bytes[i + 2] == b'\r' && bytes[i + 3] == b'\n' {
                    terminator_found = true;
                }
                i += 2;
            }
            b'\n' => {
                return Err(Error::InvalidHandshake(
                    "Invalid line ending: expected CRLF".into(),
                ));
            }
            _ => i += 1,
        }
    }

    if !terminator_found {
        return Err(Error::InvalidHandshake(
            "Missing CRLFCRLF header terminator".into(),
        ));
    }
    Ok(())
}

/// Parse HTTP headers from an iterator of lines into a case-insensitive HashMap.
///
/// Optionally checks for duplicate security-critical headers when `security_headers` is provided.
///
/// # Arguments
/// * `lines` - Iterator over header lines (after the request/status line)
/// * `security_headers` - Optional slice of header names that should not be duplicated
///
/// # Returns
/// A HashMap with lowercase header names as keys and trimmed values.
///
/// # Errors
/// Returns `Error::InvalidHandshake` if a header is malformed, uses obsolete
/// line folding, or a security-critical header is duplicated. Returns
/// `Error::InvalidHeaderValue` if a header value contains invalid characters.
fn parse_headers<'a, I>(
    lines: I,
    security_headers: Option<&[&str]>,
) -> Result<HashMap<String, String>>
where
    I: Iterator<Item = &'a str>,
{
    let mut headers: HashMap<String, String> = HashMap::new();

    for line in lines {
        if line.is_empty() {
            break;
        }
        // Reject obsolete line folding (continuation lines start with SP/HTAB).
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(Error::InvalidHandshake(
                "Obsolete header line folding is not allowed".into(),
            ));
        }
        let Some((raw_name, raw_value)) = line.split_once(':') else {
            return Err(Error::InvalidHandshake(
                "Malformed header line: missing ':'".into(),
            ));
        };

        // RFC 9110: no whitespace is allowed between field name and colon.
        if !is_valid_token(raw_name) {
            return Err(Error::InvalidHandshake(format!(
                "Invalid header name: {}",
                raw_name
            )));
        }

        let name_lower = raw_name.to_ascii_lowercase();
        validate_header_value(&name_lower, raw_value)?;
        let value = trim_ows(raw_value).to_string();

        #[allow(clippy::collapsible_if)]
        if let Some(sec_headers) = security_headers {
            if sec_headers.contains(&name_lower.as_str()) && headers.contains_key(&name_lower) {
                return Err(Error::InvalidHandshake(format!(
                    "Duplicate header: {}",
                    raw_name
                )));
            }
        }

        headers.insert(name_lower, value);
    }

    Ok(headers)
}

/// Validate that a header value does not contain CR, LF, or other control characters.
///
/// # Errors
/// Returns `Error::InvalidHeaderValue` if the value contains CR, LF, or other
/// ASCII control characters (HTAB is permitted in HTTP header values).
fn validate_header_value(header_name: &str, value: &str) -> Result<()> {
    if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(Error::InvalidHeaderValue {
            header: header_name.to_string(),
            reason: "contains CR, LF, or invalid control characters".to_string(),
        });
    }
    Ok(())
}

fn validate_header_token(header_name: &str, value: &str) -> Result<()> {
    validate_header_value(header_name, value)?;
    if !is_valid_token(value) {
        return Err(Error::InvalidHeaderValue {
            header: header_name.to_string(),
            reason: "contains invalid token characters".to_string(),
        });
    }
    Ok(())
}

fn contains_token(value: &str, expected: &str) -> bool {
    let mut found = false;
    for raw_token in value.split(',') {
        let token = trim_ows(raw_token);
        if !is_valid_token(token) {
            return false;
        }
        if token.eq_ignore_ascii_case(expected) {
            found = true;
        }
    }
    found
}

/// Computes the Sec-WebSocket-Accept value from the client's Sec-WebSocket-Key.
///
/// The accept key is calculated as: Base64(SHA-1(key + GUID))
///
/// # Example
///
/// ```
/// use rsws::protocol::handshake::compute_accept_key;
///
/// let key = "dGhlIHNhbXBsZSBub25jZQ==";
/// let accept = compute_accept_key(key);
/// assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
/// ```
pub fn compute_accept_key(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WS_GUID.as_bytes());
    let hash = hasher.finalize();
    BASE64.encode(hash)
}

/// Generate a cryptographically random `Sec-WebSocket-Key` value (RFC 6455 §4.1).
///
/// Produces 16 random bytes via CSPRNG and base64-encodes them (24 characters with padding).
///
/// # Panics
///
/// Panics if the operating system CSPRNG fails (extremely rare).
#[must_use]
pub fn generate_key() -> String {
    let mut key = [0u8; 16];
    getrandom::getrandom(&mut key).expect("failed to generate WebSocket key");
    BASE64.encode(key)
}

/// Validate the Origin header against a list of allowed origins.
///
/// # Arguments
/// * `origin` - The Origin header value from the request (may be None)
/// * `allowed` - List of allowed origin values
///
/// # Errors
/// Returns `Error::OriginNotAllowed` if:
/// - `origin` is None (an Origin header is always required by this function)
/// - `allowed` is not empty and `origin` doesn't match any value
///
/// If `allowed` is empty, any present Origin value is accepted, but a missing
/// Origin header is still rejected. To disable Origin validation entirely,
/// leave `Config::allowed_origins` as `None` instead of setting it to an empty list.
pub fn validate_origin(origin: Option<&str>, allowed: &[String]) -> Result<()> {
    let Some(origin) = origin else {
        return Err(Error::OriginNotAllowed {
            origin: "(none)".to_string(),
        });
    };

    if allowed.is_empty() {
        return Ok(());
    }

    if allowed.iter().any(|a| {
        if a.len() != origin.len() {
            return false;
        }
        a.as_bytes().ct_eq(origin.as_bytes()).into()
    }) {
        Ok(())
    } else {
        Err(Error::OriginNotAllowed {
            origin: origin.to_string(),
        })
    }
}

/// Parsed WebSocket handshake request from client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeRequest {
    /// The request path (e.g., "/chat").
    pub path: String,
    /// The Host header value.
    pub host: String,
    /// The Sec-WebSocket-Key header value.
    pub key: String,
    /// The Sec-WebSocket-Version (should be 13).
    pub version: u8,
    /// The Origin header value (optional).
    pub origin: Option<String>,
    /// The Sec-WebSocket-Protocol values (optional).
    pub protocols: Vec<String>,
    /// The Sec-WebSocket-Extensions values (optional).
    pub extensions: Vec<String>,
}

impl HandshakeRequest {
    /// Parse a WebSocket handshake request from raw HTTP data.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidHandshake`] if:
    /// - The data is not valid UTF-8 or does not use CRLF line endings.
    /// - The request line is malformed or missing.
    /// - The HTTP method is not `GET` or the HTTP version is not `HTTP/1.1`.
    /// - The request target contains invalid characters.
    /// - A header is malformed, uses obsolete line folding, or a security-critical header is duplicated.
    /// - Any required headers are missing: `Upgrade`, `Connection`, `Host`, `Sec-WebSocket-Key`, `Sec-WebSocket-Version`.
    /// - The `Upgrade` header is not `websocket`.
    /// - The `Connection` header does not contain `upgrade`.
    /// - The `Sec-WebSocket-Version` is not a canonical decimal integer.
    /// - The `Sec-WebSocket-Protocol` or `Sec-WebSocket-Extensions` header is invalid.
    ///
    /// Returns [`Error::InvalidHeaderValue`] if a header value contains invalid
    /// control characters.
    pub fn parse(data: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(data)
            .map_err(|_| Error::InvalidHandshake("Invalid UTF-8".into()))?;
        validate_http_line_endings(text)?;
        let mut lines = text.split("\r\n");

        // Parse request line: "GET /path HTTP/1.1"
        let request_line = lines
            .next()
            .ok_or_else(|| Error::InvalidHandshake("Empty request".into()))?;
        let mut parts = request_line.split(' ');
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or_default();
        let http_version = parts.next().unwrap_or_default();
        if method.is_empty()
            || target.is_empty()
            || http_version.is_empty()
            || parts.next().is_some()
        {
            return Err(Error::InvalidHandshake("Invalid request line".into()));
        }

        if method != "GET" {
            return Err(Error::InvalidHandshake(format!(
                "Expected GET method, got {}",
                method
            )));
        }

        if http_version != "HTTP/1.1" {
            return Err(Error::InvalidHandshake(format!(
                "Expected HTTP/1.1, got {}",
                http_version
            )));
        }

        if target.bytes().any(|b| !b.is_ascii_graphic()) {
            return Err(Error::InvalidHandshake(
                "Invalid characters in request target".into(),
            ));
        }
        let path = target.to_string();

        // Parse headers with duplicate detection for security-critical headers
        let mut headers = parse_headers(lines, Some(&REQUEST_SECURITY_HEADERS))?;

        // Validate Upgrade header
        let upgrade = headers
            .get(HEADER_UPGRADE)
            .ok_or_else(|| Error::InvalidHandshake("Missing Upgrade header".into()))?;
        if !upgrade.eq_ignore_ascii_case("websocket") {
            return Err(Error::InvalidHandshake(format!(
                "Invalid Upgrade header: {}",
                upgrade
            )));
        }

        // Validate Connection header (comma-separated tokens, exact match)
        let connection = headers
            .get(HEADER_CONNECTION)
            .ok_or_else(|| Error::InvalidHandshake("Missing Connection header".into()))?;
        if !contains_token(connection, "upgrade") {
            return Err(Error::InvalidHandshake(format!(
                "Invalid Connection header: {}",
                connection
            )));
        }

        // Extract Host header
        let host = headers
            .remove(HEADER_HOST)
            .ok_or_else(|| Error::InvalidHandshake("Missing Host header".into()))?;

        // Extract Sec-WebSocket-Key
        let key = headers
            .remove(HEADER_SEC_WEBSOCKET_KEY)
            .ok_or_else(|| Error::InvalidHandshake("Missing Sec-WebSocket-Key header".into()))?;

        // Extract Sec-WebSocket-Version
        let version_str = headers
            .remove(HEADER_SEC_WEBSOCKET_VERSION)
            .ok_or_else(|| {
                Error::InvalidHandshake("Missing Sec-WebSocket-Version header".into())
            })?;
        let version = parse_version(&version_str)?;

        // Extract optional Origin
        let origin = headers.remove(HEADER_ORIGIN);

        // Extract optional Sec-WebSocket-Protocol (comma-separated tokens)
        let protocols = match headers.remove(HEADER_SEC_WEBSOCKET_PROTOCOL) {
            Some(header) => parse_comma_separated(&header, is_valid_token).ok_or_else(|| {
                Error::InvalidHandshake("Invalid Sec-WebSocket-Protocol header".into())
            })?,
            None => Vec::new(),
        };

        // Extract optional Sec-WebSocket-Extensions (comma-separated)
        let extensions = match headers.remove(HEADER_SEC_WEBSOCKET_EXTENSIONS) {
            Some(header) => {
                parse_comma_separated(&header, |item| !item.is_empty()).ok_or_else(|| {
                    Error::InvalidHandshake("Invalid Sec-WebSocket-Extensions header".into())
                })?
            }
            None => Vec::new(),
        };

        Ok(Self {
            path,
            host,
            key,
            version,
            origin,
            protocols,
            extensions,
        })
    }

    /// Validate the handshake request according to RFC 6455.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidHandshake`] if:
    /// - The WebSocket version is not 13.
    /// - The `Sec-WebSocket-Key` is not valid Base64.
    /// - The decoded `Sec-WebSocket-Key` is not exactly 16 bytes.
    /// - The `Host` header is empty.
    pub fn validate(&self) -> Result<()> {
        // Version must be 13
        if self.version != 13 {
            return Err(Error::InvalidHandshake(format!(
                "Unsupported WebSocket version: {} (expected 13)",
                self.version
            )));
        }

        // Key must be 16 bytes when decoded (24 chars base64 with padding)
        match BASE64.decode(&self.key) {
            Ok(decoded) => {
                if decoded.len() != 16 {
                    return Err(Error::InvalidHandshake(format!(
                        "Sec-WebSocket-Key must be 16 bytes, got {}",
                        decoded.len()
                    )));
                }
            }
            Err(_) => {
                return Err(Error::InvalidHandshake(
                    "Invalid Sec-WebSocket-Key: not valid Base64".into(),
                ));
            }
        }

        // Host must not be empty
        if self.host.is_empty() {
            return Err(Error::InvalidHandshake(
                "Host header cannot be empty".into(),
            ));
        }

        Ok(())
    }

    /// Validate the handshake request against protocol rules and runtime config.
    ///
    /// This performs `Self::validate()` and additionally enforces
    /// `config.allowed_origins` when configured.
    ///
    /// # Errors
    ///
    /// - Any error from [`Self::validate`]
    /// - [`Error::OriginNotAllowed`] if origin policy rejects the request
    pub fn validate_with_config(&self, config: &crate::config::Config) -> Result<()> {
        self.validate()?;

        if let Some(allowed) = config.allowed_origins.as_ref() {
            validate_origin(self.origin.as_deref(), allowed)?;
        }

        Ok(())
    }

    /// Parse a handshake request with size limit.
    ///
    /// # Errors
    ///
    /// - `Error::HandshakeTooLarge` if data exceeds max_size
    /// - Other handshake errors as per `parse()`
    pub fn parse_with_limit(data: &[u8], max_size: usize) -> Result<Self> {
        if data.len() > max_size {
            return Err(Error::HandshakeTooLarge {
                size: data.len(),
                max: max_size,
            });
        }
        Self::parse(data)
    }

    /// Parse and validate a handshake request using the limits in `config`.
    ///
    /// # Errors
    ///
    /// - [`Error::HandshakeTooLarge`] if data exceeds `config.limits.max_handshake_size`
    /// - Any error from [`Self::parse`] or [`Self::validate_with_config`]
    pub fn parse_with_config(data: &[u8], config: &crate::config::Config) -> Result<Self> {
        let request = Self::parse_with_limit(data, config.limits.max_handshake_size)?;
        request.validate_with_config(config)?;
        Ok(request)
    }

    /// Read, parse, and validate a handshake request from an async buffered
    /// stream, enforcing `config.limits.max_handshake_size` and the configured
    /// Origin policy.
    ///
    /// Bytes after the header terminator remain buffered in `reader`, so the
    /// same reader can be passed to [`crate::Connection`] without losing any
    /// WebSocket frames that were read ahead.
    ///
    /// # Errors
    ///
    /// - [`Error::HandshakeTooLarge`] if the header block exceeds the configured limit
    /// - [`Error::Io`] if reading fails
    /// - Any error from [`Self::parse_with_config`]
    #[cfg(feature = "async-tokio")]
    pub async fn read<R>(reader: &mut R, config: &crate::config::Config) -> Result<Self>
    where
        R: tokio::io::AsyncBufRead + Unpin,
    {
        let data = read_bounded_http(reader, config.limits.max_handshake_size).await?;
        Self::parse_with_config(&data, config)
    }
}

/// WebSocket handshake response from server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeResponse {
    /// The Sec-WebSocket-Accept value.
    pub accept: String,
    /// The selected Sec-WebSocket-Protocol (optional).
    pub protocol: Option<String>,
    /// The negotiated Sec-WebSocket-Extensions (optional).
    pub extensions: Vec<String>,
}

impl HandshakeResponse {
    /// Create a handshake response from a validated request.
    ///
    /// Note: this echoes the first requested subprotocol. Servers that support
    /// specific subprotocols should use [`Self::from_request_with_protocol`] to
    /// select only a supported protocol.
    #[must_use]
    pub fn from_request(req: &HandshakeRequest) -> Self {
        Self {
            accept: compute_accept_key(&req.key),
            protocol: req.protocols.first().cloned(),
            extensions: Vec::new(), // No extensions supported yet
        }
    }

    /// Create a handshake response selecting the first requested subprotocol
    /// that is present in `supported`.
    #[must_use]
    pub fn from_request_with_protocol(req: &HandshakeRequest, supported: &[String]) -> Self {
        let protocol = req
            .protocols
            .iter()
            .find(|requested| supported.iter().any(|s| s == *requested))
            .cloned();
        Self {
            accept: compute_accept_key(&req.key),
            protocol,
            extensions: Vec::new(),
        }
    }

    /// Write the HTTP response to a buffer.
    ///
    /// All header values are validated before anything is appended to `buf`,
    /// so on error the buffer is left unchanged.
    ///
    /// # Errors
    /// Returns `Error::InvalidHeaderValue` if any header value contains invalid
    /// characters.
    pub fn write(&self, buf: &mut Vec<u8>) -> Result<()> {
        // Validate everything before touching the output buffer.
        validate_header_value("Sec-WebSocket-Accept", &self.accept)?;
        if let Some(ref proto) = self.protocol {
            validate_header_token("Sec-WebSocket-Protocol", proto)?;
        }
        for ext in &self.extensions {
            validate_header_value("Sec-WebSocket-Extensions", ext)?;
        }

        buf.extend_from_slice(b"HTTP/1.1 101 Switching Protocols\r\n");
        buf.extend_from_slice(b"Upgrade: websocket\r\n");
        buf.extend_from_slice(b"Connection: Upgrade\r\n");
        buf.extend_from_slice(b"Sec-WebSocket-Accept: ");
        buf.extend_from_slice(self.accept.as_bytes());
        buf.extend_from_slice(b"\r\n");

        if let Some(ref proto) = self.protocol {
            buf.extend_from_slice(b"Sec-WebSocket-Protocol: ");
            buf.extend_from_slice(proto.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }

        for ext in &self.extensions {
            buf.extend_from_slice(b"Sec-WebSocket-Extensions: ");
            buf.extend_from_slice(ext.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }

        buf.extend_from_slice(b"\r\n");
        Ok(())
    }

    /// Parse a WebSocket handshake response from raw HTTP data.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidHandshake`] if:
    /// - The data is not valid UTF-8 or does not use CRLF line endings.
    /// - The response is empty or the status line is malformed.
    /// - The status code is not `101 Switching Protocols`.
    /// - A header is malformed, uses obsolete line folding, or a security-critical header is duplicated.
    /// - Any required headers are missing: `Upgrade`, `Connection`, `Sec-WebSocket-Accept`.
    /// - The `Upgrade` header is not `websocket`.
    /// - The `Connection` header does not contain `upgrade`.
    /// - The `Sec-WebSocket-Protocol` or `Sec-WebSocket-Extensions` header is invalid.
    ///
    /// Returns [`Error::InvalidHeaderValue`] if the status reason or a header
    /// value contains invalid control characters.
    pub fn parse(data: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(data)
            .map_err(|_| Error::InvalidHandshake("Invalid UTF-8".into()))?;
        validate_http_line_endings(text)?;
        let mut lines = text.split("\r\n");

        // Parse status line: "HTTP/1.1 101 Switching Protocols"
        let status_line = lines
            .next()
            .ok_or_else(|| Error::InvalidHandshake("Empty response".into()))?;

        let mut status_parts = status_line.splitn(3, ' ');
        let http_version = status_parts.next().unwrap_or_default();
        let status_code = status_parts.next().unwrap_or_default();

        if http_version != "HTTP/1.1" || status_code != "101" {
            return Err(Error::InvalidHandshake(format!(
                "Expected 101 status, got: {}",
                status_line
            )));
        }
        if let Some(reason) = status_parts.next() {
            validate_header_value("status reason", reason)?;
        }

        let mut headers = parse_headers(lines, Some(&RESPONSE_SECURITY_HEADERS))?;

        // Validate Upgrade header
        let upgrade = headers
            .get(HEADER_UPGRADE)
            .ok_or_else(|| Error::InvalidHandshake("Missing Upgrade header in response".into()))?;
        if !upgrade.eq_ignore_ascii_case("websocket") {
            return Err(Error::InvalidHandshake(format!(
                "Invalid Upgrade header: {}",
                upgrade
            )));
        }

        // Validate Connection header (comma-separated tokens, exact match)
        let connection = headers.get(HEADER_CONNECTION).ok_or_else(|| {
            Error::InvalidHandshake("Missing Connection header in response".into())
        })?;
        if !contains_token(connection, "upgrade") {
            return Err(Error::InvalidHandshake(format!(
                "Invalid Connection header: {}",
                connection
            )));
        }

        // Extract Sec-WebSocket-Accept
        let accept = headers
            .remove(HEADER_SEC_WEBSOCKET_ACCEPT)
            .ok_or_else(|| Error::InvalidHandshake("Missing Sec-WebSocket-Accept header".into()))?;
        if accept.is_empty() {
            return Err(Error::InvalidHandshake(
                "Empty Sec-WebSocket-Accept header".into(),
            ));
        }

        // Extract optional protocol
        let protocol = match headers.remove(HEADER_SEC_WEBSOCKET_PROTOCOL) {
            Some(value) => {
                if !is_valid_token(&value) {
                    return Err(Error::InvalidHandshake(
                        "Invalid Sec-WebSocket-Protocol header in response".into(),
                    ));
                }
                Some(value)
            }
            None => None,
        };

        // Extract optional extensions
        let extensions = match headers.remove(HEADER_SEC_WEBSOCKET_EXTENSIONS) {
            Some(header) => {
                parse_comma_separated(&header, |item| !item.is_empty()).ok_or_else(|| {
                    Error::InvalidHandshake(
                        "Invalid Sec-WebSocket-Extensions header in response".into(),
                    )
                })?
            }
            None => Vec::new(),
        };

        Ok(Self {
            accept,
            protocol,
            extensions,
        })
    }

    /// Read and parse a handshake response from an async buffered stream,
    /// enforcing `max_size` on the header block.
    ///
    /// Bytes after the header terminator remain buffered in `reader`.
    ///
    /// # Errors
    ///
    /// - [`Error::HandshakeTooLarge`] if the header block exceeds `max_size`
    /// - [`Error::Io`] if reading fails
    /// - Any error from [`Self::parse`]
    #[cfg(feature = "async-tokio")]
    pub async fn read<R>(reader: &mut R, max_size: usize) -> Result<Self>
    where
        R: tokio::io::AsyncBufRead + Unpin,
    {
        let data = read_bounded_http(reader, max_size).await?;
        Self::parse(&data)
    }

    /// Verify the `Sec-WebSocket-Accept` value against the expected key (RFC 6455 §4.1 step 7).
    ///
    /// Uses constant-time comparison to prevent timing attacks.
    ///
    /// # Errors
    ///
    /// Returns [`Error::AcceptKeyMismatch`] if the accept value doesn't match.
    pub fn verify(&self, key: &str) -> Result<()> {
        let expected = compute_accept_key(key);
        if expected.as_bytes().ct_eq(self.accept.as_bytes()).into() {
            Ok(())
        } else {
            Err(Error::AcceptKeyMismatch)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    // Test 1: RFC 6455 example verification
    #[test]
    fn test_compute_accept_key_rfc_example() {
        // RFC 6455 Section 1.3 example
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let expected = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
        assert_eq!(compute_accept_key(key), expected);
    }

    // Test 2: Full client request parsing
    #[test]
    fn test_parse_valid_request() {
        let request = b"GET /chat HTTP/1.1\r\n\
            Host: server.example.com\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 13\r\n\
            Origin: http://example.com\r\n\
            Sec-WebSocket-Protocol: chat, superchat\r\n\
            \r\n";

        let req = HandshakeRequest::parse(request).unwrap();
        assert_eq!(req.path, "/chat");
        assert_eq!(req.host, "server.example.com");
        assert_eq!(req.key, "dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(req.version, 13);
        assert_eq!(req.origin, Some("http://example.com".to_string()));
        assert_eq!(req.protocols, vec!["chat", "superchat"]);
    }

    // Test 3: Missing Sec-WebSocket-Key
    #[test]
    fn test_parse_request_missing_key() {
        let request = b"GET /chat HTTP/1.1\r\n\
            Host: server.example.com\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Version: 13\r\n\
            \r\n";

        let result = HandshakeRequest::parse(request);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, Error::InvalidHandshake(msg) if msg.contains("Sec-WebSocket-Key")));
    }

    // Test 4: Missing Upgrade header
    #[test]
    fn test_parse_request_missing_upgrade() {
        let request = b"GET /chat HTTP/1.1\r\n\
            Host: server.example.com\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 13\r\n\
            \r\n";

        let result = HandshakeRequest::parse(request);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, Error::InvalidHandshake(msg) if msg.contains("Upgrade")));
    }

    // Test 5: Wrong WebSocket version
    #[test]
    fn test_parse_request_wrong_version() {
        let request = b"GET /chat HTTP/1.1\r\n\
            Host: server.example.com\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 8\r\n\
            \r\n";

        let req = HandshakeRequest::parse(request).unwrap();
        let result = req.validate();
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, Error::InvalidHandshake(msg) if msg.contains("version")));
    }

    // Test 6: Validation rules
    #[test]
    fn test_validate_request() {
        // Valid request
        let valid_req = HandshakeRequest {
            path: "/chat".to_string(),
            host: "example.com".to_string(),
            key: "dGhlIHNhbXBsZSBub25jZQ==".to_string(), // 16 bytes when decoded
            version: 13,
            origin: None,
            protocols: vec![],
            extensions: vec![],
        };
        assert!(valid_req.validate().is_ok());

        // Invalid key length
        let invalid_key_req = HandshakeRequest {
            key: "c2hvcnQ=".to_string(), // "short" - only 5 bytes
            ..valid_req.clone()
        };
        assert!(invalid_key_req.validate().is_err());

        // Invalid version
        let invalid_version_req = HandshakeRequest {
            version: 12,
            ..valid_req.clone()
        };
        assert!(invalid_version_req.validate().is_err());
    }

    // Test 7: Generate response from request
    #[test]
    fn test_response_from_request() {
        let req = HandshakeRequest {
            path: "/chat".to_string(),
            host: "example.com".to_string(),
            key: "dGhlIHNhbXBsZSBub25jZQ==".to_string(),
            version: 13,
            origin: None,
            protocols: vec!["chat".to_string(), "superchat".to_string()],
            extensions: vec![],
        };

        let resp = HandshakeResponse::from_request(&req);
        assert_eq!(resp.accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert_eq!(resp.protocol, Some("chat".to_string()));
    }

    // Test 8: Serialize response to bytes
    #[test]
    fn test_response_write() {
        let resp = HandshakeResponse {
            accept: "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=".to_string(),
            protocol: Some("chat".to_string()),
            extensions: vec![],
        };

        let mut buf = Vec::new();
        resp.write(&mut buf).unwrap();
        let response_str = String::from_utf8(buf).unwrap();

        assert!(response_str.contains("HTTP/1.1 101 Switching Protocols"));
        assert!(response_str.contains("Upgrade: websocket"));
        assert!(response_str.contains("Connection: Upgrade"));
        assert!(response_str.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
        assert!(response_str.contains("Sec-WebSocket-Protocol: chat"));
        assert!(response_str.ends_with("\r\n\r\n"));
    }

    // Test 9: Parse server response
    #[test]
    fn test_parse_response() {
        let response = b"HTTP/1.1 101 Switching Protocols\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\
            Sec-WebSocket-Protocol: chat\r\n\
            \r\n";

        let resp = HandshakeResponse::parse(response).unwrap();
        assert_eq!(resp.accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert_eq!(resp.protocol, Some("chat".to_string()));
    }

    // Test 10: Request → Response → Validate accept key
    #[test]
    fn test_roundtrip() {
        let request = b"GET /chat HTTP/1.1\r\n\
            Host: server.example.com\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 13\r\n\
            \r\n";

        // Parse request
        let req = HandshakeRequest::parse(request).unwrap();
        assert!(req.validate().is_ok());

        // Generate response
        let resp = HandshakeResponse::from_request(&req);

        // Write response
        let mut buf = Vec::new();
        resp.write(&mut buf).unwrap();

        // Parse response
        let parsed_resp = HandshakeResponse::parse(&buf).unwrap();

        // Verify accept key matches
        let expected_accept = compute_accept_key(&req.key);
        assert_eq!(parsed_resp.accept, expected_accept);
        assert_eq!(parsed_resp.accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn test_origin_allowed() {
        let allowed = vec![
            "https://example.com".to_string(),
            "https://app.example.com".to_string(),
        ];
        assert!(validate_origin(Some("https://example.com"), &allowed).is_ok());
        assert!(validate_origin(Some("https://app.example.com"), &allowed).is_ok());
    }

    #[test]
    fn test_origin_not_allowed() {
        let allowed = vec!["https://example.com".to_string()];
        let result = validate_origin(Some("https://evil.com"), &allowed);
        assert!(matches!(result, Err(Error::OriginNotAllowed { .. })));
    }

    #[test]
    fn test_origin_missing_when_required() {
        let allowed = vec!["https://example.com".to_string()];
        let result = validate_origin(None, &allowed);
        assert!(matches!(result, Err(Error::OriginNotAllowed { .. })));
    }

    #[test]
    fn test_origin_validation_empty_list_requires_origin() {
        let allowed: Vec<String> = vec![];
        assert!(validate_origin(Some("https://anything.com"), &allowed).is_ok());
        assert!(matches!(
            validate_origin(None, &allowed),
            Err(Error::OriginNotAllowed { .. })
        ));
    }

    #[test]
    fn test_validate_with_config_rejects_disallowed_origin() {
        let req = HandshakeRequest {
            path: "/".to_string(),
            host: "example.com".to_string(),
            key: "dGhlIHNhbXBsZSBub25jZQ==".to_string(),
            version: 13,
            origin: Some("https://evil.com".to_string()),
            protocols: vec![],
            extensions: vec![],
        };
        let config = Config::server().with_allowed_origins(vec!["https://example.com".to_string()]);

        let result = req.validate_with_config(&config);
        assert!(matches!(result, Err(Error::OriginNotAllowed { .. })));
    }

    #[test]
    fn test_case_insensitive_headers() {
        let request = b"GET /chat HTTP/1.1\r\n\
            HOST: server.example.com\r\n\
            UPGRADE: WebSocket\r\n\
            CONNECTION: upgrade\r\n\
            SEC-WEBSOCKET-KEY: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            SEC-WEBSOCKET-VERSION: 13\r\n\
            \r\n";

        let req = HandshakeRequest::parse(request).unwrap();
        assert_eq!(req.host, "server.example.com");
        assert_eq!(req.key, "dGhlIHNhbXBsZSBub25jZQ==");
        assert!(req.validate().is_ok());
    }

    #[test]
    fn test_duplicate_host_header_rejected() {
        let request = b"GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Host: evil.com\r\n\
Upgrade: websocket\r\n\
Connection: Upgrade\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n\r\n";

        let result = HandshakeRequest::parse(request);
        assert!(matches!(
            result,
            Err(Error::InvalidHandshake(msg)) if msg.contains("Duplicate")
        ));
    }

    #[test]
    fn test_handshake_too_large() {
        let large_data = vec![b'A'; 10000];
        let result = HandshakeRequest::parse_with_limit(&large_data, 8192);
        assert!(matches!(result, Err(Error::HandshakeTooLarge { .. })));
    }

    #[test]
    fn test_handshake_at_limit() {
        let valid = b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
        let result = HandshakeRequest::parse_with_limit(valid, 8192);
        assert!(result.is_ok());
    }

    // Test 12: Invalid HTTP method
    #[test]
    fn test_invalid_http_method() {
        let request = b"POST /chat HTTP/1.1\r\n\
            Host: server.example.com\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 13\r\n\
            \r\n";

        let result = HandshakeRequest::parse(request);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, Error::InvalidHandshake(msg) if msg.contains("GET")));
    }

    // Test 13: Invalid HTTP version
    #[test]
    fn test_invalid_http_version() {
        let request = b"GET /chat HTTP/1.0\r\n\
            Host: server.example.com\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 13\r\n\
            \r\n";

        let result = HandshakeRequest::parse(request);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, Error::InvalidHandshake(msg) if msg.contains("HTTP/1.1")));
    }

    #[test]
    fn test_invalid_http_version_with_suffix_rejected() {
        let request = b"GET /chat HTTP/1.1x\r\n\
            Host: server.example.com\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 13\r\n\
            \r\n";

        let result = HandshakeRequest::parse(request);
        assert!(result.is_err());
    }

    // Test 14: Missing Host header
    #[test]
    fn test_missing_host_header() {
        let request = b"GET /chat HTTP/1.1\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 13\r\n\
            \r\n";

        let result = HandshakeRequest::parse(request);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, Error::InvalidHandshake(msg) if msg.contains("Host")));
    }

    // Test 15: Response missing accept header
    #[test]
    fn test_response_missing_accept() {
        let response = b"HTTP/1.1 101 Switching Protocols\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            \r\n";

        let result = HandshakeResponse::parse(response);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, Error::InvalidHandshake(msg) if msg.contains("Sec-WebSocket-Accept"))
        );
    }

    #[test]
    fn test_response_status_1010_rejected() {
        let response = b"HTTP/1.1 1010 Not Switching Protocols\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Accept: test\r\n\
            \r\n";

        let result = HandshakeResponse::parse(response);
        assert!(result.is_err());
    }

    #[test]
    fn test_crlf_in_accept_rejected() {
        let response = HandshakeResponse {
            accept: "ok\r\nX-Injected: evil".to_string(),
            protocol: None,
            extensions: vec![],
        };
        let mut buf = Vec::new();
        let result = response.write(&mut buf);
        assert!(matches!(result, Err(Error::InvalidHeaderValue { .. })));
    }

    #[test]
    fn test_crlf_in_protocol_rejected() {
        let response = HandshakeResponse {
            accept: "dGhlIHNhbXBsZSBub25jZQ==".to_string(),
            protocol: Some("chat\r\nX-Injected: evil".to_string()),
            extensions: vec![],
        };
        let mut buf = Vec::new();
        let result = response.write(&mut buf);
        assert!(matches!(result, Err(Error::InvalidHeaderValue { .. })));
    }

    #[test]
    fn test_crlf_in_extension_rejected() {
        let response = HandshakeResponse {
            accept: "dGhlIHNhbXBsZSBub25jZQ==".to_string(),
            protocol: None,
            extensions: vec!["permessage-deflate\nX-Evil: bad".to_string()],
        };
        let mut buf = Vec::new();
        let result = response.write(&mut buf);
        assert!(matches!(result, Err(Error::InvalidHeaderValue { .. })));
    }

    #[test]
    fn test_valid_protocol_accepted() {
        let response = HandshakeResponse {
            accept: "dGhlIHNhbXBsZSBub25jZQ==".to_string(),
            protocol: Some("chat".to_string()),
            extensions: vec!["permessage-deflate".to_string()],
        };
        let mut buf = Vec::new();
        let result = response.write(&mut buf);
        assert!(result.is_ok());
        assert!(!buf.is_empty());
    }

    #[test]
    fn test_request_rejects_bare_lf() {
        let request = b"GET /chat HTTP/1.1\nHost: example.com\nUpgrade: websocket\nConnection: Upgrade\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\nSec-WebSocket-Version: 13\n\n";
        assert!(HandshakeRequest::parse(request).is_err());
    }

    #[test]
    fn test_request_rejects_whitespace_before_colon() {
        let request = b"GET /chat HTTP/1.1\r\nHost : example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
        assert!(HandshakeRequest::parse(request).is_err());
    }

    #[test]
    fn test_request_rejects_connection_substring_match() {
        let request = b"GET /chat HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: xupgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
        assert!(HandshakeRequest::parse(request).is_err());
    }

    #[test]
    fn test_request_rejects_duplicate_origin() {
        let request = b"GET /chat HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nOrigin: https://example.com\r\nOrigin: https://evil.com\r\n\r\n";
        assert!(HandshakeRequest::parse(request).is_err());
    }

    #[test]
    fn test_empty_allowed_origins_rejects_missing_origin() {
        let req = HandshakeRequest {
            path: "/".to_string(),
            host: "example.com".to_string(),
            key: "dGhlIHNhbXBsZSBub25jZQ==".to_string(),
            version: 13,
            origin: None,
            protocols: vec![],
            extensions: vec![],
        };
        let config = Config::server().with_allowed_origins(vec![]);
        assert!(matches!(
            req.validate_with_config(&config),
            Err(Error::OriginNotAllowed { .. })
        ));
    }

    #[test]
    fn test_response_write_failure_does_not_modify_buffer() {
        let response = HandshakeResponse {
            accept: "dGhlIHNhbXBsZSBub25jZQ==".to_string(),
            protocol: Some("chat\r\nX-Injected: evil".to_string()),
            extensions: vec![],
        };
        let mut buf = b"prefix".to_vec();
        let result = response.write(&mut buf);
        assert!(matches!(result, Err(Error::InvalidHeaderValue { .. })));
        assert_eq!(buf, b"prefix");
    }

    #[test]
    fn test_parse_with_config_enforces_size_limit() {
        let large_data = vec![b'A'; 10000];
        let config = Config::server();
        assert!(matches!(
            HandshakeRequest::parse_with_config(&large_data, &config),
            Err(Error::HandshakeTooLarge { .. })
        ));
    }

    #[test]
    fn test_response_rejects_bare_lf() {
        let response = b"HTTP/1.1 101 Switching Protocols\nUpgrade: websocket\nConnection: Upgrade\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\n\n";
        assert!(HandshakeResponse::parse(response).is_err());
    }

    #[cfg(feature = "async-tokio")]
    #[tokio::test]
    async fn test_async_read_preserves_trailing_bytes() {
        use tokio::io::{AsyncReadExt, BufReader};

        let request = b"GET /chat HTTP/1.1\r\n\
            Host: example.com\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 13\r\n\r\nTRAILING";
        let data = request.to_vec();
        let mut reader = BufReader::new(&data[..]);
        let config = Config::server();

        let req = HandshakeRequest::read(&mut reader, &config).await.unwrap();
        assert_eq!(req.path, "/chat");

        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"TRAILING");
    }

    #[cfg(feature = "async-tokio")]
    #[tokio::test]
    async fn test_async_read_enforces_size_limit() {
        let mut data = b"GET / HTTP/1.1\r\nHost: example.com\r\n".to_vec();
        data.extend(std::iter::repeat_n(b'A', 10_000));
        data.extend_from_slice(b"\r\n\r\n");
        let mut reader = tokio::io::BufReader::new(&data[..]);
        let config = Config::server();

        let result = HandshakeRequest::read(&mut reader, &config).await;
        assert!(matches!(result, Err(Error::HandshakeTooLarge { .. })));
    }

    #[cfg(feature = "async-tokio")]
    #[tokio::test]
    async fn test_async_read_response_enforces_exact_size_limit() {
        let response = b"HTTP/1.1 101 Switching Protocols\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
        let max_size = response.len();

        let mut exact = tokio::io::BufReader::new(&response[..]);
        let parsed = HandshakeResponse::read(&mut exact, max_size).await.unwrap();
        assert_eq!(parsed.accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");

        let mut too_small = tokio::io::BufReader::new(&response[..]);
        let result = HandshakeResponse::read(&mut too_small, max_size - 1).await;
        assert!(matches!(result, Err(Error::HandshakeTooLarge { .. })));
    }

    #[cfg(feature = "async-tokio")]
    #[tokio::test]
    async fn test_async_read_small_buffer_boundary() {
        use tokio::io::{AsyncReadExt, BufReader};

        let request = b"GET /chat HTTP/1.1\r\n\
            Host: example.com\r\n\
            Upgrade: websocket\r\n\
            Connection: Upgrade\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
            Sec-WebSocket-Version: 13\r\n\r\nTRAILING-BYTES";
        let data = request.to_vec();
        // A small capacity forces the CRLFCRLF terminator across buffer chunks.
        let mut reader = BufReader::with_capacity(7, &data[..]);
        let config = Config::server();

        let req = HandshakeRequest::read(&mut reader, &config).await.unwrap();
        assert_eq!(req.path, "/chat");

        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"TRAILING-BYTES");
    }

    #[test]
    fn test_connection_header_rejects_unicode_whitespace() {
        let request = b"GET /chat HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: \xc2\xa0upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
        assert!(HandshakeRequest::parse(request).is_err());
    }

    #[test]
    fn test_version_rejects_non_canonical_forms() {
        for version in ["013", "+13", "-1", "13.0"] {
            let request = format!(
                "GET /chat HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: {}\r\n\r\n",
                version
            );
            assert!(
                HandshakeRequest::parse(request.as_bytes()).is_err(),
                "version {:?} should be rejected",
                version
            );
        }
    }

    #[test]
    fn test_handshake_rejects_bare_cr_line_endings() {
        let request = b"GET /chat HTTP/1.1\rHost: example.com\rUpgrade: websocket\rConnection: Upgrade\rSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\rSec-WebSocket-Version: 13\r\r";
        assert!(HandshakeRequest::parse(request).is_err());

        let response = b"HTTP/1.1 101 Switching Protocols\rUpgrade: websocket\rConnection: Upgrade\rSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\r";
        assert!(HandshakeResponse::parse(response).is_err());
    }
}
