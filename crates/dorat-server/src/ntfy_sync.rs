//! Dynamic signed tunnel address synchronization to `ntfy.sh` (or configured compatible server).
//!
//! Uses existing workspace dependencies (`tokio-rustls` + `webpki-roots` + `hyper` HTTP/1.1 client)
//! with zero additional external crates. Publishes raw JSON-encoded [`SignedTunnelAnnouncement`]
//! bodies via `POST <ntfy_base_url>/<topic_id>` with `Content-Type: text/plain; charset=utf-8` so
//! `GET <ntfy_base_url>/<topic_id>/json?poll=1&since=12h` returns NDJSON lines whose `.message`
//! field parses directly into [`SignedTunnelAnnouncement`].

use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dorat_core::fixed_url::{
    DEFAULT_NTFY_BASE_URL, FixedUrlIdentity, NTFY_REFRESH_INTERVAL_SECS,
};
use dorat_core::protocol::{TunnelLogEntry, TunnelLogLevel};
use http::{HeaderMap, Method, Request, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;

/// Capped exponential retry backoff schedule (`2s -> 5s -> 15s -> 60s`).
pub const NTFY_RETRY_BACKOFF_SECS: &[u64] = &[2, 5, 15, 60];

const DEFAULT_PUBLISH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RETRY_AFTER_SECS: u64 = 3600;
const MAX_ERROR_BODY_BYTES: usize = 512;

/// Error returned when publishing a signed announcement to `ntfy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NtfyPublishError {
    /// Transient failure (network error, timeout, HTTP 429, or HTTP 5xx).
    Transient {
        message: String,
        retry_after_secs: Option<u64>,
    },
    /// Non-retryable failure (invalid URL, signing error, or HTTP 3xx/4xx except 429).
    Permanent { message: String },
}

impl NtfyPublishError {
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient { .. })
    }

    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::Transient {
                retry_after_secs, ..
            } => *retry_after_secs,
            Self::Permanent { .. } => None,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Transient { message, .. } | Self::Permanent { message } => message,
        }
    }
}

impl std::fmt::Display for NtfyPublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for NtfyPublishError {}

/// Injectable async publisher seam for `ntfy` HTTP POST requests.
pub trait NtfyPublisher: Send + Sync + 'static {
    fn publish(
        &self,
        publish_url: String,
        body: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), NtfyPublishError>> + Send>>;
}

/// Default production publisher using `tokio-rustls` + `webpki-roots` + `hyper` HTTP/1.1.
#[derive(Debug, Clone)]
pub struct HttpsNtfyPublisher {
    timeout: Duration,
}

impl Default for HttpsNtfyPublisher {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_PUBLISH_TIMEOUT,
        }
    }
}

impl HttpsNtfyPublisher {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }

    fn tls_config() -> Arc<ClientConfig> {
        static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
        Arc::clone(CONFIG.get_or_init(|| {
            let mut roots = RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let cfg = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("rustls default protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(cfg)
        }))
    }
}

impl NtfyPublisher for HttpsNtfyPublisher {
    fn publish(
        &self,
        publish_url: String,
        body: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), NtfyPublishError>> + Send>> {
        let timeout = self.timeout;
        Box::pin(async move {
            let target = parse_https_publish_url(&publish_url)?;
            let run = async {
                let tcp = TcpStream::connect((target.host.as_str(), target.port))
                    .await
                    .map_err(|e| NtfyPublishError::Transient {
                        message: format!("ntfy connect failed: {e}"),
                        retry_after_secs: None,
                    })?;
                let _ = tcp.set_nodelay(true);

                let server_name = parse_server_name(&target.host).map_err(|msg| {
                    NtfyPublishError::Permanent {
                        message: msg.to_string(),
                    }
                })?;
                let connector = TlsConnector::from(HttpsNtfyPublisher::tls_config());
                let tls = connector.connect(server_name, tcp).await.map_err(|e| {
                    NtfyPublishError::Transient {
                        message: format!("ntfy TLS handshake failed: {e}"),
                        retry_after_secs: None,
                    }
                })?;

                let (mut sender, conn) = http1::handshake(TokioIo::new(tls)).await.map_err(|e| {
                    NtfyPublishError::Transient {
                        message: format!("ntfy HTTP handshake failed: {e}"),
                        retry_after_secs: None,
                    }
                })?;
                tokio::spawn(async move {
                    if let Err(e) = conn.await {
                        tracing::debug!(error = %e, "ntfy HTTP/1 connection closed");
                    }
                });

                let req = Request::builder()
                    .method(Method::POST)
                    .uri(&target.path)
                    .header(header::HOST, &target.host_header)
                    .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                    .header(header::CONTENT_LENGTH, body.len())
                    .header(
                        header::USER_AGENT,
                        format!("dorat/{}", dorat_core::DORAT_BUILD_VERSION),
                    )
                    .header(header::CONNECTION, "close")
                    .body(Full::new(Bytes::from(body)))
                    .map_err(|e| NtfyPublishError::Permanent {
                        message: format!("failed to build ntfy request: {e}"),
                    })?;

                let resp = sender
                    .send_request(req)
                    .await
                    .map_err(|e| NtfyPublishError::Transient {
                        message: format!("ntfy request failed: {e}"),
                        retry_after_secs: None,
                    })?;

                let status = resp.status();
                let retry_after_secs = parse_retry_after_secs(resp.headers());

                if status.is_success() {
                    // Drain response body best-effort before closing.
                    let _ = resp.into_body().collect().await;
                    return Ok(());
                }

                let mut body_snippet = String::new();
                if let Ok(collected) = resp.into_body().collect().await {
                    let bytes = collected.to_bytes();
                    let slice = &bytes[..bytes.len().min(MAX_ERROR_BODY_BYTES)];
                    body_snippet = String::from_utf8_lossy(slice).trim().to_string();
                }
                let detail = if body_snippet.is_empty() {
                    format!("HTTP {}", status.as_u16())
                } else {
                    format!("HTTP {}: {body_snippet}", status.as_u16())
                };

                if status == http::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                    Err(NtfyPublishError::Transient {
                        message: detail,
                        retry_after_secs,
                    })
                } else {
                    Err(NtfyPublishError::Permanent { message: detail })
                }
            };

            match tokio::time::timeout(timeout, run).await {
                Ok(res) => res,
                Err(_) => Err(NtfyPublishError::Transient {
                    message: format!("ntfy publish timed out after {}s", timeout.as_secs()),
                    retry_after_secs: None,
                }),
            }
        })
    }
}

/// Configuration for the background `ntfy` address synchronization loop.
#[derive(Debug, Clone)]
pub struct NtfySyncConfig {
    pub ntfy_base_url: String,
    pub refresh_interval: Duration,
    pub retry_backoff: Vec<Duration>,
}

impl Default for NtfySyncConfig {
    fn default() -> Self {
        Self {
            ntfy_base_url: DEFAULT_NTFY_BASE_URL.to_string(),
            refresh_interval: Duration::from_secs(NTFY_REFRESH_INTERVAL_SECS),
            retry_backoff: NTFY_RETRY_BACKOFF_SECS
                .iter()
                .copied()
                .map(Duration::from_secs)
                .collect(),
        }
    }
}

/// Active connected tunnel endpoint to sign and publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NtfySyncTarget {
    pub public_url: String,
    pub provider: String,
}

/// Handle owning the background `ntfy` sync task. Dropping it cancels the task.
pub struct NtfySyncHandle {
    target_tx: watch::Sender<Option<NtfySyncTarget>>,
    task: Option<JoinHandle<()>>,
}

impl NtfySyncHandle {
    pub fn spawn(
        identity: FixedUrlIdentity,
        publisher: Arc<dyn NtfyPublisher>,
        cfg: NtfySyncConfig,
        on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync>,
    ) -> Self {
        let (target_tx, target_rx) = watch::channel(None);
        let task = tokio::spawn(run_ntfy_sync_loop(
            identity, publisher, cfg, target_rx, on_log,
        ));
        Self {
            target_tx,
            task: Some(task),
        }
    }

    /// Updates the desired tunnel endpoint. Changing the target immediately cancels any
    /// in-flight publish attempt or backoff/refresh timer and triggers a fresh publish.
    pub fn update_target(&self, target: Option<NtfySyncTarget>) {
        self.target_tx.send_if_modified(|current| {
            if *current != target {
                *current = target;
                true
            } else {
                false
            }
        });
    }

    /// Stops syncing immediately and aborts the background task.
    pub fn stop(&mut self) {
        let _ = self.target_tx.send(None);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    /// Gracefully shuts down the background sync task.
    pub async fn shutdown(mut self) {
        self.stop();
    }
}

impl Drop for NtfySyncHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run_ntfy_sync_loop(
    identity: FixedUrlIdentity,
    publisher: Arc<dyn NtfyPublisher>,
    cfg: NtfySyncConfig,
    mut target_rx: watch::Receiver<Option<NtfySyncTarget>>,
    on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync>,
) {
    let mut attempt: usize = 0;

    loop {
        let maybe_target = target_rx.borrow_and_update().clone();
        let Some(target) = maybe_target else {
            if target_rx.changed().await.is_err() {
                break;
            }
            attempt = 0;
            continue;
        };

        let publish_url = match identity.ntfy_publish_url(&cfg.ntfy_base_url) {
            Ok(u) => u,
            Err(e) => {
                emit_log(
                    &on_log,
                    TunnelLogLevel::Error,
                    format!("Fixed URL sync error: {e}"),
                );
                if target_rx.changed().await.is_err() {
                    break;
                }
                attempt = 0;
                continue;
            }
        };

        let now_secs = unix_now_secs();
        let announcement =
            match identity.sign_announcement(&target.public_url, &target.provider, now_secs) {
                Ok(ann) => ann,
                Err(e) => {
                    emit_log(
                        &on_log,
                        TunnelLogLevel::Error,
                        format!("Fixed URL signing failed: {e}"),
                    );
                    if target_rx.changed().await.is_err() {
                        break;
                    }
                    attempt = 0;
                    continue;
                }
            };

        let body = match serde_json::to_string(&announcement) {
            Ok(s) => s,
            Err(e) => {
                emit_log(
                    &on_log,
                    TunnelLogLevel::Error,
                    format!("Fixed URL serialization failed: {e}"),
                );
                if target_rx.changed().await.is_err() {
                    break;
                }
                attempt = 0;
                continue;
            }
        };

        let publish_fut = publisher.publish(publish_url, body);
        let result = tokio::select! {
            biased;
            changed = target_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                attempt = 0;
                continue;
            }
            res = publish_fut => res,
        };

        match result {
            Ok(()) => {
                attempt = 0;
                emit_log(
                    &on_log,
                    TunnelLogLevel::Info,
                    format!("Synced fixed URL address ({})", target.provider),
                );
                tokio::select! {
                    biased;
                    changed = target_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        attempt = 0;
                    }
                    _ = tokio::time::sleep(cfg.refresh_interval) => {}
                }
            }
            Err(err) if err.is_transient() => {
                let delay = compute_retry_delay(&cfg.retry_backoff, attempt, err.retry_after_secs());
                attempt = attempt.saturating_add(1);
                emit_log(
                    &on_log,
                    TunnelLogLevel::Warn,
                    format!(
                        "Fixed URL sync failed; retrying in {}s: {}",
                        delay.as_secs(),
                        err.message()
                    ),
                );
                tokio::select! {
                    biased;
                    changed = target_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        attempt = 0;
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            Err(err) => {
                emit_log(
                    &on_log,
                    TunnelLogLevel::Error,
                    format!("Fixed URL sync error: {}", err.message()),
                );
                if target_rx.changed().await.is_err() {
                    break;
                }
                attempt = 0;
            }
        }
    }
}

fn compute_retry_delay(
    backoff: &[Duration],
    attempt: usize,
    retry_after_secs: Option<u64>,
) -> Duration {
    if let Some(secs) = retry_after_secs {
        return Duration::from_secs(secs.clamp(1, MAX_RETRY_AFTER_SECS));
    }
    if backoff.is_empty() {
        return Duration::from_secs(NTFY_RETRY_BACKOFF_SECS[0]);
    }
    backoff[attempt.min(backoff.len() - 1)]
}

fn emit_log(
    on_log: &Arc<dyn Fn(TunnelLogEntry) + Send + Sync>,
    level: TunnelLogLevel,
    message: String,
) {
    on_log(TunnelLogEntry {
        timestamp_secs: unix_now_secs(),
        level,
        message,
    });
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedHttpsTarget {
    host: String,
    port: u16,
    path: String,
    host_header: String,
}

fn parse_https_publish_url(raw: &str) -> Result<ParsedHttpsTarget, NtfyPublishError> {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err(NtfyPublishError::Permanent {
            message: "ntfy publish URL must use https://".to_string(),
        });
    };
    if rest.contains('?')
        || rest.contains('#')
        || rest
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(NtfyPublishError::Permanent {
            message: "ntfy publish URL contains forbidden characters".to_string(),
        });
    }

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(NtfyPublishError::Permanent {
            message: "ntfy publish URL authority is invalid".to_string(),
        });
    }

    let (host, port, host_header) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return Err(NtfyPublishError::Permanent {
                message: "ntfy publish URL has unclosed IPv6 literal".to_string(),
            });
        };
        let ipv6_str = &after_open[..close];
        let tail = &after_open[close + 1..];
        let port = if tail.is_empty() {
            443
        } else if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| NtfyPublishError::Permanent {
                    message: "ntfy publish URL has invalid port".to_string(),
                })?
        } else {
            return Err(NtfyPublishError::Permanent {
                message: "ntfy publish URL authority is invalid".to_string(),
            });
        };
        let host_header = if port == 443 {
            format!("[{ipv6_str}]")
        } else {
            format!("[{ipv6_str}]:{port}")
        };
        (ipv6_str.to_string(), port, host_header)
    } else if let Some((h, p_str)) = authority.split_once(':') {
        let port = p_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| NtfyPublishError::Permanent {
                message: "ntfy publish URL has invalid port".to_string(),
            })?;
        let host_header = if port == 443 {
            h.to_string()
        } else {
            format!("{h}:{port}")
        };
        (h.to_string(), port, host_header)
    } else {
        (authority.to_string(), 443, authority.to_string())
    };

    if host.is_empty() {
        return Err(NtfyPublishError::Permanent {
            message: "ntfy publish URL host is empty".to_string(),
        });
    }

    Ok(ParsedHttpsTarget {
        host,
        port,
        path: path.to_string(),
        host_header,
    })
}

fn parse_server_name(host: &str) -> Result<ServerName<'static>, &'static str> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ServerName::IpAddress(ip.into()));
    }
    ServerName::try_from(host.to_string()).map_err(|_| "invalid TLS server name for ntfy host")
}

/// Parses an integer `Retry-After` delta-seconds header (if present).
pub(crate) fn parse_retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_https_publish_url_cases() {
        let t = parse_https_publish_url("https://ntfy.sh/dorat-abc123").unwrap();
        assert_eq!(t.host, "ntfy.sh");
        assert_eq!(t.port, 443);
        assert_eq!(t.path, "/dorat-abc123");
        assert_eq!(t.host_header, "ntfy.sh");

        let t2 = parse_https_publish_url("https://ntfy.example:8443/topic").unwrap();
        assert_eq!(t2.host, "ntfy.example");
        assert_eq!(t2.port, 8443);
        assert_eq!(t2.path, "/topic");
        assert_eq!(t2.host_header, "ntfy.example:8443");

        assert!(parse_https_publish_url("http://ntfy.sh/dorat-abc123").is_err());
        assert!(parse_https_publish_url("https://user:pass@ntfy.sh/topic").is_err());
        assert!(parse_https_publish_url("https://ntfy.sh/topic?poll=1").is_err());
    }

    #[test]
    fn test_parse_retry_after_secs() {
        let mut h = HeaderMap::new();
        assert_eq!(parse_retry_after_secs(&h), None);
        h.insert(header::RETRY_AFTER, "12".parse().unwrap());
        assert_eq!(parse_retry_after_secs(&h), Some(12));
        h.insert(header::RETRY_AFTER, "0".parse().unwrap());
        assert_eq!(parse_retry_after_secs(&h), None);
        h.insert(header::RETRY_AFTER, "not-a-number".parse().unwrap());
        assert_eq!(parse_retry_after_secs(&h), None);
    }
}
