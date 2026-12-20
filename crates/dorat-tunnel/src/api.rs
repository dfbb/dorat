//! Cloudflare Quick Tunnel provisioning client (`POST https://api.trycloudflare.com/tunnel`).

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use bytes::Bytes;
use http::{Request, StatusCode, header};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::error::TunnelError;

const PROVISION_HOST: &str = "api.trycloudflare.com";
const PROVISION_PORT: u16 = 443;
const PROVISION_PATH: &str = "/tunnel";
const PROVISION_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum accepted response body size from `api.trycloudflare.com/tunnel` (64 KiB).
pub const MAX_PROVISION_RESPONSE_BYTES: usize = 64 * 1024;
/// Minimum backoff floor enforced on HTTP 429 Too Many Requests.
pub const MIN_429_RETRY_AFTER: Duration = Duration::from_secs(15);
/// Upper clamp for server-provided `Retry-After` headers (1 hour).
const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);

/// Credentials returned by `POST https://api.trycloudflare.com/tunnel`.
///
/// Implements a manual `Debug` that redacts `tunnel_secret` so secrets never leak
/// into logs or diagnostic output.
#[derive(Clone, PartialEq, Eq)]
pub struct QuickTunnelCredentials {
    pub tunnel_id: [u8; 16],
    pub account_tag: String,
    pub tunnel_secret: Vec<u8>,
    /// Normalized lowercase hostname without scheme or trailing slash
    /// (e.g. `bright-otter-1234.trycloudflare.com`).
    pub hostname: String,
}

impl QuickTunnelCredentials {
    /// Returns the canonical public HTTPS URL with explicit port (`https://<hostname>:443`).
    pub fn public_url(&self) -> String {
        format!("https://{}:443", self.hostname)
    }

    /// Formats `tunnel_id` as a canonical lowercase 36-character UUID string.
    pub fn tunnel_id_string(&self) -> String {
        format_uuid(&self.tunnel_id)
    }
}

impl fmt::Debug for QuickTunnelCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuickTunnelCredentials")
            .field("tunnel_id", &self.tunnel_id_string())
            .field("account_tag", &self.account_tag)
            .field("tunnel_secret", &"[REDACTED]")
            .field("hostname", &self.hostname)
            .finish()
    }
}

#[derive(Deserialize)]
struct ApiResponseEnvelope {
    success: bool,
    result: Option<ApiTunnelResult>,
    #[serde(default)]
    errors: Vec<ApiErrorItem>,
}

#[derive(Deserialize)]
struct ApiTunnelResult {
    id: String,
    #[allow(dead_code)]
    #[serde(default)]
    name: String,
    hostname: String,
    account_tag: String,
    secret: String,
}

#[derive(Deserialize)]
struct ApiErrorItem {
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    message: String,
}

/// Parses and validates a JSON response body from `api.trycloudflare.com/tunnel`.
///
/// - Enforces the `64 KiB` body cap.
/// - Strictly validates 36-character UUID into `[u8; 16]`.
/// - Strips a leading `https://` from `hostname` and validates hostname syntax.
/// - Preserves decoded `tunnel_secret` length verbatim (only requiring non-empty).
pub fn parse_quick_tunnel_response(body: &[u8]) -> Result<QuickTunnelCredentials, TunnelError> {
    if body.len() > MAX_PROVISION_RESPONSE_BYTES {
        return Err(TunnelError::ProvisionInvalidResponse(format!(
            "response body exceeds {} byte limit",
            MAX_PROVISION_RESPONSE_BYTES
        )));
    }
    let envelope: ApiResponseEnvelope = serde_json::from_slice(body).map_err(|e| {
        TunnelError::ProvisionInvalidResponse(format!("malformed JSON response: {e}"))
    })?;

    if !envelope.success {
        let (code, message) = envelope
            .errors
            .into_iter()
            .next()
            .map(|err| {
                let msg = if err.message.trim().is_empty() {
                    "Cloudflare API returned success=false".to_string()
                } else {
                    err.message
                };
                (err.code, msg)
            })
            .unwrap_or_else(|| (None, "Cloudflare API returned success=false".to_string()));
        return Err(TunnelError::ProvisionApi { code, message });
    }

    let result = envelope.result.ok_or_else(|| {
        TunnelError::ProvisionInvalidResponse("missing result field in response".to_string())
    })?;

    let tunnel_id = parse_uuid_strict(&result.id)?;

    let account_tag = result.account_tag.trim().to_string();
    if account_tag.is_empty() {
        return Err(TunnelError::ProvisionInvalidResponse(
            "empty account_tag in provisioning response".to_string(),
        ));
    }

    let tunnel_secret = BASE64_STANDARD
        .decode(result.secret.trim())
        .map_err(|_| {
            TunnelError::ProvisionInvalidResponse(
                "invalid base64 tunnel secret in provisioning response".to_string(),
            )
        })?;
    if tunnel_secret.is_empty() {
        return Err(TunnelError::ProvisionInvalidResponse(
            "empty tunnel secret in provisioning response".to_string(),
        ));
    }

    let hostname = normalize_hostname(&result.hostname)?;

    Ok(QuickTunnelCredentials {
        tunnel_id,
        account_tag,
        tunnel_secret,
        hostname,
    })
}

/// Provisions a fresh ephemeral Cloudflare Quick Tunnel via
/// `POST https://api.trycloudflare.com/tunnel`.
pub async fn provision_quick_tunnel() -> Result<QuickTunnelCredentials, TunnelError> {
    tokio::time::timeout(PROVISION_TIMEOUT, provision_quick_tunnel_inner())
        .await
        .map_err(|_| TunnelError::ProvisionTimeout)?
}

async fn provision_quick_tunnel_inner() -> Result<QuickTunnelCredentials, TunnelError> {
    crate::quic::ensure_crypto_provider();

    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls_config =
        rustls::ClientConfig::builder_with_provider(crate::quic::ring_crypto_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| TunnelError::TlsConfig(format!("invalid TLS protocol versions: {e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(tls_config));

    let tcp = TcpStream::connect((PROVISION_HOST, PROVISION_PORT))
        .await
        .map_err(|e| TunnelError::ProvisionNetwork(format!("TCP connect failed: {e}")))?;
    let _ = tcp.set_nodelay(true);

    let server_name = ServerName::try_from(PROVISION_HOST).map_err(|e| {
        TunnelError::TlsConfig(format!("invalid provisioning SNI hostname: {e}"))
    })?;
    let tls_stream = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| TunnelError::ProvisionNetwork(format!("TLS handshake failed: {e}")))?;

    let io = TokioIo::new(tls_stream);
    let (mut sender, conn) = http1::handshake(io)
        .await
        .map_err(|e| TunnelError::ProvisionNetwork(format!("HTTP/1.1 handshake failed: {e}")))?;

    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    let _conn_driver = AbortOnDrop(tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::debug!(error = %e, "quick tunnel provisioning HTTP connection closed");
        }
    }));

    let user_agent = format!("dorat/{}", env!("CARGO_PKG_VERSION"));
    let request = Request::builder()
        .method(http::Method::POST)
        .uri(PROVISION_PATH)
        .header(header::HOST, PROVISION_HOST)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .header(header::USER_AGENT, user_agent)
        .header(header::CONNECTION, "close")
        .body(Empty::<Bytes>::new())
        .map_err(|e| TunnelError::ProvisionNetwork(format!("failed to build request: {e}")))?;

    let response = sender
        .send_request(request)
        .await
        .map_err(|e| TunnelError::ProvisionNetwork(format!("HTTP request failed: {e}")))?;

    let status = response.status();
    let retry_after_header = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let limited = Limited::new(response.into_body(), MAX_PROVISION_RESPONSE_BYTES);
    let body_bytes = limited
        .collect()
        .await
        .map_err(|e| {
            TunnelError::ProvisionInvalidResponse(format!(
                "failed reading provisioning response body (limit {} KiB): {e}",
                MAX_PROVISION_RESPONSE_BYTES / 1024
            ))
        })?
        .to_bytes();

    drop(_conn_driver);

    if !status.is_success() {
        return Err(classify_provision_http_status(
            status,
            retry_after_header.as_deref(),
            &body_bytes,
            SystemTime::now(),
        ));
    }

    parse_quick_tunnel_response(&body_bytes)
}

/// Classifies a non-2xx HTTP response from `api.trycloudflare.com/tunnel`.
///
/// - HTTP `429`: retryable, parses `Retry-After` and enforces a `>= 15s` minimum backoff floor.
/// - HTTP `5xx`: retryable, parses `Retry-After` if present.
/// - HTTP `408`: retryable, parses `Retry-After` if present.
/// - HTTP `400`/`401`/`403` (and other client `4xx`): fatal, non-retryable.
pub fn classify_provision_http_status(
    status: StatusCode,
    retry_after_header: Option<&str>,
    body: &[u8],
    now: SystemTime,
) -> TunnelError {
    let parsed_retry = retry_after_header.and_then(|raw| parse_retry_after_at(raw, now));
    let message = extract_error_message(body)
        .unwrap_or_else(|| status.canonical_reason().unwrap_or("HTTP error").to_string());

    if status == StatusCode::TOO_MANY_REQUESTS {
        let backoff = parsed_retry
            .unwrap_or(MIN_429_RETRY_AFTER)
            .max(MIN_429_RETRY_AFTER);
        return TunnelError::ProvisionHttpStatus {
            status: status.as_u16(),
            message,
            retry_after: Some(backoff),
            fatal: false,
        };
    }

    if status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT {
        return TunnelError::ProvisionHttpStatus {
            status: status.as_u16(),
            message,
            retry_after: parsed_retry,
            fatal: false,
        };
    }

    if status.is_client_error() {
        return TunnelError::ProvisionHttpStatus {
            status: status.as_u16(),
            message,
            retry_after: None,
            fatal: true,
        };
    }

    TunnelError::ProvisionHttpStatus {
        status: status.as_u16(),
        message,
        retry_after: parsed_retry,
        fatal: false,
    }
}

fn extract_error_message(body: &[u8]) -> Option<String> {
    let envelope: ApiResponseEnvelope = serde_json::from_slice(body).ok()?;
    let first = envelope.errors.into_iter().next()?;
    let trimmed = first.message.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(160).collect())
    }
}

/// Parses an HTTP `Retry-After` header value (delta-seconds or HTTP-date fallback)
/// relative to `SystemTime::now()`.
pub fn parse_retry_after(raw: &str) -> Option<Duration> {
    parse_retry_after_at(raw, SystemTime::now())
}

/// Parses an HTTP `Retry-After` header value relative to an explicit `now` timestamp.
pub fn parse_retry_after_at(raw: &str, now: SystemTime) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER));
    }

    let target_unix = parse_http_date_unix(trimmed)?;
    let now_unix = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let delta = target_unix.saturating_sub(now_unix);
    Some(Duration::from_secs(delta).min(MAX_RETRY_AFTER))
}

/// Parses RFC 7231 HTTP-date (IMF-fixdate, RFC 850, or asctime) into Unix seconds (UTC).
fn parse_http_date_unix(s: &str) -> Option<u64> {
    let s = s.trim();
    // IMF-fixdate: "Sun, 06 Nov 1994 08:49:37 GMT"
    if let Some((_, rest)) = s.split_once(',') {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() == 5 && parts[4].eq_ignore_ascii_case("GMT") {
            let day: u32 = parts[0].parse().ok()?;
            let month = parse_month(parts[1])?;
            let year: i32 = parts[2].parse().ok()?;
            let (hour, min, sec) = parse_hms(parts[3])?;
            return civil_to_unix(year, month, day, hour, min, sec);
        }
        // RFC 850: "Sunday, 06-Nov-94 08:49:37 GMT"
        if parts.len() == 3 && parts[2].eq_ignore_ascii_case("GMT") {
            let dmy: Vec<&str> = parts[0].split('-').collect();
            if dmy.len() == 3 {
                let day: u32 = dmy[0].parse().ok()?;
                let month = parse_month(dmy[1])?;
                let mut year: i32 = dmy[2].parse().ok()?;
                if year < 100 {
                    year += if year >= 70 { 1900 } else { 2000 };
                }
                let (hour, min, sec) = parse_hms(parts[1])?;
                return civil_to_unix(year, month, day, hour, min, sec);
            }
        }
        return None;
    }

    // ANSI C asctime(): "Sun Nov  6 08:49:37 1994"
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() == 5 {
        let month = parse_month(parts[1])?;
        let day: u32 = parts[2].parse().ok()?;
        let (hour, min, sec) = parse_hms(parts[3])?;
        let year: i32 = parts[4].parse().ok()?;
        return civil_to_unix(year, month, day, hour, min, sec);
    }

    None
}

fn parse_month(m: &str) -> Option<u32> {
    match m.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn parse_hms(s: &str) -> Option<(u32, u32, u32)> {
    let mut it = s.split(':');
    let h: u32 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let sec: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() || h > 23 || m > 59 || sec > 60 {
        return None;
    }
    Some((h, m, sec.min(59)))
}

/// Converts a UTC Gregorian date/time into seconds since 1970-01-01T00:00:00Z
/// using Howard Hinnant's civil-from-days inverse algorithm.
fn civil_to_unix(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<u64> {
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day > max_day {
        return None;
    }
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400); // [0, 399]
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    let days = era * 146_097 + doe - 719_468;
    if days < 0 {
        return None;
    }
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec))?;
    u64::try_from(total_secs).ok()
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Strictly parses a 36-character hyphenated UUID (`8-4-4-4-12`) into raw big-endian bytes.
pub fn parse_uuid_strict(raw: &str) -> Result<[u8; 16], TunnelError> {
    let bytes = raw.as_bytes();
    if bytes.len() != 36
        || bytes[8] != b'-'
        || bytes[13] != b'-'
        || bytes[18] != b'-'
        || bytes[23] != b'-'
    {
        return Err(TunnelError::ProvisionInvalidResponse(
            "invalid tunnel UUID format (expected 36-char hyphenated UUID)".to_string(),
        ));
    }

    let mut out = [0u8; 16];
    let mut out_idx = 0usize;
    let mut i = 0usize;
    while i < 36 {
        if i == 8 || i == 13 || i == 18 || i == 23 {
            i += 1;
            continue;
        }
        let hi = hex_nibble(bytes[i]).ok_or_else(|| {
            TunnelError::ProvisionInvalidResponse("non-hex digit in tunnel UUID".to_string())
        })?;
        let lo = hex_nibble(bytes[i + 1]).ok_or_else(|| {
            TunnelError::ProvisionInvalidResponse("non-hex digit in tunnel UUID".to_string())
        })?;
        out[out_idx] = (hi << 4) | lo;
        out_idx += 1;
        i += 2;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn format_uuid(bytes: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(36);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx == 4 || idx == 6 || idx == 8 || idx == 10 {
            s.push('-');
        }
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn normalize_hostname(raw: &str) -> Result<String, TunnelError> {
    let mut h = raw.trim();
    if h.as_bytes()
        .get(..8)
        .is_some_and(|head| head.eq_ignore_ascii_case(b"https://"))
    {
        h = &h[8..];
    }
    h = h.trim_end_matches('/');

    if h.is_empty() || h.len() > 253 || !h.contains('.') {
        return Err(TunnelError::ProvisionInvalidResponse(
            "invalid tunnel hostname in provisioning response".to_string(),
        ));
    }

    for label in h.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(TunnelError::ProvisionInvalidResponse(
                "invalid DNS label in tunnel hostname".to_string(),
            ));
        }
    }

    Ok(h.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_json(id: &str, hostname: &str, secret_bytes: &[u8]) -> Vec<u8> {
        let secret_b64 = BASE64_STANDARD.encode(secret_bytes);
        serde_json::to_vec(&serde_json::json!({
            "success": true,
            "result": {
                "id": id,
                "name": "quick-test",
                "hostname": hostname,
                "account_tag": "acct-tag-123",
                "secret": secret_b64,
            },
            "errors": []
        }))
        .unwrap()
    }

    #[test]
    fn test_parse_quick_tunnel_response_valid_arbitrary_secret_len() {
        for secret_len in [16usize, 32, 48] {
            let secret: Vec<u8> = (0..secret_len).map(|i| (i as u8).wrapping_mul(7) ^ 0xA5).collect();
            let body = sample_json(
                "12345678-9abc-def0-1234-56789abcdef0",
                "https://Bright-Otter-42.trycloudflare.com/",
                &secret,
            );
            let creds = parse_quick_tunnel_response(&body).expect("valid response");
            assert_eq!(creds.tunnel_secret, secret);
            assert_eq!(creds.tunnel_secret.len(), secret_len);
            assert_eq!(creds.hostname, "bright-otter-42.trycloudflare.com");
            assert_eq!(
                creds.public_url(),
                "https://bright-otter-42.trycloudflare.com:443"
            );
            assert_eq!(creds.account_tag, "acct-tag-123");
            assert_eq!(
                creds.tunnel_id,
                [
                    0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x12, 0x34, 0x56, 0x78, 0x9a,
                    0xbc, 0xde, 0xf0
                ]
            );
            assert_eq!(
                creds.tunnel_id_string(),
                "12345678-9abc-def0-1234-56789abcdef0"
            );

            // Manual Debug must redact tunnel_secret.
            let dbg = format!("{creds:?}");
            assert!(dbg.contains("[REDACTED]"));
            let b64 = BASE64_STANDARD.encode(&secret);
            assert!(!dbg.contains(&b64));
        }
    }

    #[test]
    fn test_parse_quick_tunnel_response_api_errors() {
        let body = br#"{"success":false,"result":null,"errors":[{"code":1001,"message":"quota exceeded"}]}"#;
        let err = parse_quick_tunnel_response(body).unwrap_err();
        assert!(!err.is_fatal());
        match err {
            TunnelError::ProvisionApi { code, message } => {
                assert_eq!(code, Some(1001));
                assert_eq!(message, "quota exceeded");
            }
            other => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn test_parse_quick_tunnel_response_rejects_bad_uuid_and_oversized() {
        let bad_uuid = sample_json("not-a-uuid", "ok.trycloudflare.com", b"0123456789abcdef");
        assert!(matches!(
            parse_quick_tunnel_response(&bad_uuid),
            Err(TunnelError::ProvisionInvalidResponse(_))
        ));

        let empty_secret = sample_json(
            "12345678-9abc-def0-1234-56789abcdef0",
            "ok.trycloudflare.com",
            b"",
        );
        assert!(matches!(
            parse_quick_tunnel_response(&empty_secret),
            Err(TunnelError::ProvisionInvalidResponse(_))
        ));

        let bad_host = sample_json(
            "12345678-9abc-def0-1234-56789abcdef0",
            "https://bad.trycloudflare.com/path?x=1",
            b"secret-bytes",
        );
        assert!(matches!(
            parse_quick_tunnel_response(&bad_host),
            Err(TunnelError::ProvisionInvalidResponse(_))
        ));

        let oversized = vec![b' '; MAX_PROVISION_RESPONSE_BYTES + 1];
        assert!(matches!(
            parse_quick_tunnel_response(&oversized),
            Err(TunnelError::ProvisionInvalidResponse(_))
        ));
    }

    #[test]
    fn test_retry_after_on_429_min_15s_and_5xx() {
        // Fixed reference clock: 2026-12-12T18:00:00Z = 1797098400
        let now_unix = civil_to_unix(2026, 12, 12, 18, 0, 0).unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(now_unix);

        // 429 without Retry-After -> enforces 15s floor
        let err = classify_provision_http_status(StatusCode::TOO_MANY_REQUESTS, None, b"", now);
        assert!(!err.is_fatal());
        assert_eq!(err.retry_after(), Some(Duration::from_secs(15)));

        // 429 with smaller Retry-After (3s) -> clamped up to 15s floor
        let err =
            classify_provision_http_status(StatusCode::TOO_MANY_REQUESTS, Some("3"), b"", now);
        assert!(!err.is_fatal());
        assert_eq!(err.retry_after(), Some(Duration::from_secs(15)));

        // 429 with larger Retry-After (45s) -> honored verbatim
        let err =
            classify_provision_http_status(StatusCode::TOO_MANY_REQUESTS, Some("45"), b"", now);
        assert!(!err.is_fatal());
        assert_eq!(err.retry_after(), Some(Duration::from_secs(45)));

        // 429 with HTTP-date 90s in the future -> honored
        let err = classify_provision_http_status(
            StatusCode::TOO_MANY_REQUESTS,
            Some("Sat, 12 Dec 2026 18:01:30 GMT"),
            b"",
            now,
        );
        assert!(!err.is_fatal());
        assert_eq!(err.retry_after(), Some(Duration::from_secs(90)));

        // 503 with delta-seconds Retry-After (7s) -> honored without 15s floor
        let err =
            classify_provision_http_status(StatusCode::SERVICE_UNAVAILABLE, Some("7"), b"", now);
        assert!(!err.is_fatal());
        assert_eq!(err.retry_after(), Some(Duration::from_secs(7)));

        // 502 with HTTP-date Retry-After -> honored
        let err = classify_provision_http_status(
            StatusCode::BAD_GATEWAY,
            Some("Sat, 12 Dec 2026 18:00:20 GMT"),
            b"",
            now,
        );
        assert!(!err.is_fatal());
        assert_eq!(err.retry_after(), Some(Duration::from_secs(20)));

        // 400 / 401 / 403 -> fatal non-retryable
        for fatal_status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
        ] {
            let err = classify_provision_http_status(fatal_status, Some("30"), b"", now);
            assert!(err.is_fatal(), "status {fatal_status} must be fatal");
            assert_eq!(err.retry_after(), None);
        }
    }

    #[test]
    fn test_normalize_hostname_handles_multibyte_utf8_safely() {
        assert!(normalize_hostname("中文测试域名.example.com").is_err());
        assert!(normalize_hostname("────────.example.com").is_err());
        assert_eq!(
            normalize_hostname("HTTPS://Foo-Bar.TryCloudflare.com/").unwrap(),
            "foo-bar.trycloudflare.com"
        );
    }
}
