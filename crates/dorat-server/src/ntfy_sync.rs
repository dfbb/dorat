//! Dynamic signed tunnel address synchronization to `ntfy2.com` (primary) with automatic
//! EMQX public MQTT 5.0 broker (`broker.emqx.io:8883`) backup.
//!
//! Uses existing workspace dependencies (`tokio-rustls` + `webpki-roots` + `hyper` HTTP/1.1 client)
//! with zero additional external crates. Publishes raw JSON-encoded [`SignedTunnelAnnouncement`]
//! bodies via `POST <ntfy_base_url>/<topic_id>` with `Content-Type: text/plain; charset=utf-8` so
//! `GET <ntfy_base_url>/<topic_id>/json?poll=1&since=12h` returns NDJSON lines whose `.message`
//! field parses directly into [`SignedTunnelAnnouncement`], and mirrors the same signed JSON as a
//! retained MQTT 5.0 message (`Message Expiry Interval = 7200s`) on `dorat/fixed-url/<topic_id>`.

use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dorat_core::fixed_url::{
    DEFAULT_MQTT_BROKER_TLS_ADDR, DEFAULT_NTFY_BASE_URL, FixedUrlIdentity,
    NTFY_REFRESH_INTERVAL_SECS, SIGNED_RECORD_TTL_SECS,
};
use dorat_core::protocol::{TunnelLogEntry, TunnelLogLevel};
use http::{HeaderMap, Method, Request, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;

/// Capped exponential retry backoff schedule (`2s -> 5s -> 15s -> 60s`).
pub const NTFY_RETRY_BACKOFF_SECS: &[u64] = &[2, 5, 15, 60];

const DEFAULT_PUBLISH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RETRY_AFTER_SECS: u64 = 3600;
const MAX_ERROR_BODY_BYTES: usize = 512;
const MAX_MQTT_INBOUND_PACKET_BYTES: usize = 64 * 1024;
const MQTT_DEFAULT_TLS_PORT: u16 = 8883;
const MQTT_RESPONDER_KEEPALIVE_SECS: u16 = 60;
const MQTT_RESPONDER_PING_INTERVAL: Duration = Duration::from_secs(45);
const MQTT_RESPONDER_MIN_REPLY_GAP: Duration = Duration::from_millis(250);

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

/// Injectable async publisher seam for backup retained MQTT 5.0 announcements.
pub trait MqttPublisher: Send + Sync + 'static {
    fn publish_retained(
        &self,
        broker_addr: String,
        topic: String,
        payload: String,
        expiry_secs: u32,
    ) -> Pin<Box<dyn Future<Output = Result<(), NtfyPublishError>> + Send>>;

    /// Optional persistent MQTT 5.0 live responder loop that answers browser discovery probes
    /// published to `dorat/fixed-url/<topic_id>/req` when a public broker's retained store is
    /// unavailable or evicted under load.
    fn run_responder(
        &self,
        _broker_addr: String,
        _identity: FixedUrlIdentity,
        _target_rx: watch::Receiver<Option<NtfySyncTarget>>,
        _on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync>,
    ) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        None
    }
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

/// Default production MQTT 5.0 over TLS publisher (`broker.emqx.io:8883`) using `tokio-rustls`
/// + `webpki-roots` with zero external MQTT crates.
#[derive(Debug, Clone)]
pub struct Mqtt5TlsPublisher {
    timeout: Duration,
}

impl Default for Mqtt5TlsPublisher {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_PUBLISH_TIMEOUT,
        }
    }
}

impl Mqtt5TlsPublisher {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }
}

impl MqttPublisher for Mqtt5TlsPublisher {
    fn publish_retained(
        &self,
        broker_addr: String,
        topic: String,
        payload: String,
        expiry_secs: u32,
    ) -> Pin<Box<dyn Future<Output = Result<(), NtfyPublishError>> + Send>> {
        let timeout = self.timeout;
        Box::pin(async move {
            let (host, port) = parse_mqtt_broker_addr(&broker_addr)?;
            let run = async {
                let tcp = TcpStream::connect((host.as_str(), port))
                    .await
                    .map_err(|e| NtfyPublishError::Transient {
                        message: format!("MQTT connect failed ({host}:{port}): {e}"),
                        retry_after_secs: None,
                    })?;
                let _ = tcp.set_nodelay(true);

                let server_name = parse_server_name(&host).map_err(|msg| {
                    NtfyPublishError::Permanent {
                        message: msg.to_string(),
                    }
                })?;
                let connector = TlsConnector::from(HttpsNtfyPublisher::tls_config());
                let mut tls = connector.connect(server_name, tcp).await.map_err(|e| {
                    NtfyPublishError::Transient {
                        message: format!("MQTT TLS handshake failed ({host}:{port}): {e}"),
                        retry_after_secs: None,
                    }
                })?;

                publish_mqtt5_retained_over_stream(
                    &mut tls,
                    &topic,
                    payload.as_bytes(),
                    expiry_secs,
                )
                .await
            };

            match tokio::time::timeout(timeout, run).await {
                Ok(res) => res,
                Err(_) => Err(NtfyPublishError::Transient {
                    message: format!("MQTT publish timed out after {}s", timeout.as_secs()),
                    retry_after_secs: None,
                }),
            }
        })
    }

    fn run_responder(
        &self,
        broker_addr: String,
        identity: FixedUrlIdentity,
        target_rx: watch::Receiver<Option<NtfySyncTarget>>,
        on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync>,
    ) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        let timeout = self.timeout;
        Some(Box::pin(run_mqtt5_responder_loop(
            broker_addr,
            identity,
            target_rx,
            timeout,
            on_log,
        )))
    }
}

/// Configuration for the background `ntfy` + EMQX MQTT5 address synchronization loop.
#[derive(Debug, Clone)]
pub struct NtfySyncConfig {
    pub ntfy_base_url: String,
    pub mqtt_broker_addr: Option<String>,
    pub refresh_interval: Duration,
    pub retry_backoff: Vec<Duration>,
}

impl Default for NtfySyncConfig {
    fn default() -> Self {
        Self {
            ntfy_base_url: DEFAULT_NTFY_BASE_URL.to_string(),
            mqtt_broker_addr: Some(DEFAULT_MQTT_BROKER_TLS_ADDR.to_string()),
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

/// Handle owning the background `ntfy` + EMQX MQTT5 sync tasks. Dropping it cancels them.
pub struct NtfySyncHandle {
    target_tx: watch::Sender<Option<NtfySyncTarget>>,
    task: Option<JoinHandle<()>>,
    responder_task: Option<JoinHandle<()>>,
}

impl NtfySyncHandle {
    pub fn spawn(
        identity: FixedUrlIdentity,
        publisher: Arc<dyn NtfyPublisher>,
        cfg: NtfySyncConfig,
        on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync>,
    ) -> Self {
        Self::spawn_with_backup(identity, publisher, None, cfg, on_log)
    }

    pub fn spawn_with_backup(
        identity: FixedUrlIdentity,
        publisher: Arc<dyn NtfyPublisher>,
        mqtt_publisher: Option<Arc<dyn MqttPublisher>>,
        cfg: NtfySyncConfig,
        on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync>,
    ) -> Self {
        let (target_tx, target_rx) = watch::channel(None);
        let responder_task = match (&mqtt_publisher, &cfg.mqtt_broker_addr) {
            (Some(mqtt), Some(addr)) if !addr.trim().is_empty() => mqtt
                .run_responder(
                    addr.clone(),
                    identity.clone(),
                    target_tx.subscribe(),
                    Arc::clone(&on_log),
                )
                .map(tokio::spawn),
            _ => None,
        };
        let task = tokio::spawn(run_ntfy_sync_loop(
            identity,
            publisher,
            mqtt_publisher,
            cfg,
            target_rx,
            on_log,
        ));
        Self {
            target_tx,
            task: Some(task),
            responder_task,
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

    /// Stops syncing immediately and aborts the background tasks.
    pub fn stop(&mut self) {
        let _ = self.target_tx.send(None);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(task) = self.responder_task.take() {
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
    mqtt_publisher: Option<Arc<dyn MqttPublisher>>,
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

        let publish_url = identity
            .ntfy_publish_url(&cfg.ntfy_base_url)
            .map_err(|e| NtfyPublishError::Permanent {
                message: e.to_string(),
            });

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

        let primary_fut = {
            let publisher = Arc::clone(&publisher);
            let body = body.clone();
            async move {
                match publish_url {
                    Ok(url) => publisher.publish(url, body).await,
                    Err(err) => Err(err),
                }
            }
        };

        let backup_fut = {
            let mqtt_pub = mqtt_publisher.clone();
            let broker_addr = cfg.mqtt_broker_addr.clone();
            let topic = identity.mqtt_topic();
            let body = body.clone();
            async move {
                match (mqtt_pub, broker_addr) {
                    (Some(mqtt), Some(addr)) if !addr.trim().is_empty() => Some(
                        mqtt.publish_retained(
                            addr,
                            topic,
                            body,
                            SIGNED_RECORD_TTL_SECS as u32,
                        )
                        .await,
                    ),
                    _ => None,
                }
            }
        };

        let (primary_res, backup_res) = tokio::select! {
            biased;
            changed = target_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                attempt = 0;
                continue;
            }
            res = async { tokio::join!(primary_fut, backup_fut) } => res,
        };

        match (primary_res, backup_res) {
            (Ok(()), None) => {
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
            (Ok(()), Some(Ok(()))) => {
                attempt = 0;
                emit_log(
                    &on_log,
                    TunnelLogLevel::Info,
                    format!(
                        "Synced fixed URL address ({}, ntfy + EMQX MQTT)",
                        target.provider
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
                    _ = tokio::time::sleep(cfg.refresh_interval) => {}
                }
            }
            (Ok(()), Some(Err(mqtt_err))) => {
                attempt = 0;
                emit_log(
                    &on_log,
                    TunnelLogLevel::Warn,
                    format!("EMQX MQTT backup sync failed: {}", mqtt_err.message()),
                );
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
            (Err(ntfy_err), Some(Ok(()))) => {
                attempt = 0;
                emit_log(
                    &on_log,
                    TunnelLogLevel::Warn,
                    format!(
                        "Fixed URL ntfy sync failed ({}); using EMQX MQTT backup",
                        ntfy_err.message()
                    ),
                );
                emit_log(
                    &on_log,
                    TunnelLogLevel::Info,
                    format!(
                        "Synced fixed URL address via EMQX MQTT ({})",
                        target.provider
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
                    _ = tokio::time::sleep(cfg.refresh_interval) => {}
                }
            }
            (Err(ntfy_err), backup_err_opt) => {
                let backup_err = backup_err_opt.and_then(Result::err);
                let is_transient = ntfy_err.is_transient()
                    || backup_err
                        .as_ref()
                        .is_some_and(NtfyPublishError::is_transient);
                let combined_msg = match &backup_err {
                    Some(me) => format!("{}; EMQX MQTT backup: {}", ntfy_err.message(), me.message()),
                    None => ntfy_err.message().to_string(),
                };
                if is_transient {
                    let retry_after = ntfy_err
                        .retry_after_secs()
                        .or_else(|| backup_err.as_ref().and_then(NtfyPublishError::retry_after_secs));
                    let delay = compute_retry_delay(&cfg.retry_backoff, attempt, retry_after);
                    attempt = attempt.saturating_add(1);
                    emit_log(
                        &on_log,
                        TunnelLogLevel::Warn,
                        format!(
                            "Fixed URL sync failed; retrying in {}s: {combined_msg}",
                            delay.as_secs()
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
                } else {
                    emit_log(
                        &on_log,
                        TunnelLogLevel::Error,
                        format!("Fixed URL sync error: {combined_msg}"),
                    );
                    if target_rx.changed().await.is_err() {
                        break;
                    }
                    attempt = 0;
                }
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

fn parse_mqtt_broker_addr(raw: &str) -> Result<(String, u16), NtfyPublishError> {
    let trimmed = raw.trim();
    let authority = trimmed.strip_prefix("mqtts://").unwrap_or(trimmed);
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('@')
        || authority.contains('?')
        || authority.contains('#')
        || authority
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(NtfyPublishError::Permanent {
            message: format!("invalid MQTT broker address '{raw}'"),
        });
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return Err(NtfyPublishError::Permanent {
                message: "MQTT broker address has unclosed IPv6 literal".to_string(),
            });
        };
        let host = &after_open[..close];
        let tail = &after_open[close + 1..];
        let port = if tail.is_empty() {
            MQTT_DEFAULT_TLS_PORT
        } else if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| NtfyPublishError::Permanent {
                    message: "MQTT broker address has invalid port".to_string(),
                })?
        } else {
            return Err(NtfyPublishError::Permanent {
                message: format!("invalid MQTT broker address '{raw}'"),
            });
        };
        if host.is_empty() {
            return Err(NtfyPublishError::Permanent {
                message: "MQTT broker host is empty".to_string(),
            });
        }
        return Ok((host.to_string(), port));
    }
    if let Some((h, p_str)) = authority.split_once(':') {
        if h.is_empty() {
            return Err(NtfyPublishError::Permanent {
                message: "MQTT broker host is empty".to_string(),
            });
        }
        let port = p_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| NtfyPublishError::Permanent {
                message: "MQTT broker address has invalid port".to_string(),
            })?;
        Ok((h.to_string(), port))
    } else {
        Ok((authority.to_string(), MQTT_DEFAULT_TLS_PORT))
    }
}

fn encode_mqtt_varint(mut val: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

fn encode_mqtt_str(s: &str, out: &mut Vec<u8>) -> Result<(), NtfyPublishError> {
    let bytes = s.as_bytes();
    let len = u16::try_from(bytes.len()).map_err(|_| NtfyPublishError::Permanent {
        message: "MQTT string exceeds 65535 bytes".to_string(),
    })?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn build_mqtt5_connect_with_keepalive(
    client_id: &str,
    keepalive_secs: u16,
) -> Result<Vec<u8>, NtfyPublishError> {
    let mut body = Vec::with_capacity(32 + client_id.len());
    encode_mqtt_str("MQTT", &mut body)?;
    body.push(5); // Protocol Level 5 (MQTT 5.0)
    body.push(0x02); // Clean Start = 1
    body.extend_from_slice(&keepalive_secs.to_be_bytes());
    body.push(0); // Properties Length = 0
    encode_mqtt_str(client_id, &mut body)?;

    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    pkt.push(0x10); // CONNECT
    encode_mqtt_varint(body.len(), &mut pkt);
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

fn build_mqtt5_connect(client_id: &str) -> Result<Vec<u8>, NtfyPublishError> {
    build_mqtt5_connect_with_keepalive(client_id, 30)
}

fn build_mqtt5_subscribe(topic_filter: &str, packet_id: u16) -> Result<Vec<u8>, NtfyPublishError> {
    let mut body = Vec::with_capacity(8 + topic_filter.len());
    body.extend_from_slice(&packet_id.to_be_bytes());
    body.push(0); // Properties Length = 0
    encode_mqtt_str(topic_filter, &mut body)?;
    body.push(0x00); // QoS 0

    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    pkt.push(0x82); // SUBSCRIBE
    encode_mqtt_varint(body.len(), &mut pkt);
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

fn build_mqtt5_publish_qos0_retained(
    topic: &str,
    payload: &[u8],
    expiry_secs: u32,
) -> Result<Vec<u8>, NtfyPublishError> {
    let mut body = Vec::with_capacity(14 + topic.len() + payload.len());
    encode_mqtt_str(topic, &mut body)?;
    // MQTT 5.0 Properties: 0x02 = Message Expiry Interval (u32 BE)
    body.push(5);
    body.push(0x02);
    body.extend_from_slice(&expiry_secs.to_be_bytes());
    body.extend_from_slice(payload);

    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    // PUBLISH (0x30) | QoS 0 | RETAIN (0x01) = 0x31
    pkt.push(0x31);
    encode_mqtt_varint(body.len(), &mut pkt);
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

fn build_mqtt5_publish_retained(
    topic: &str,
    payload: &[u8],
    packet_id: u16,
    expiry_secs: u32,
) -> Result<Vec<u8>, NtfyPublishError> {
    let mut body = Vec::with_capacity(16 + topic.len() + payload.len());
    encode_mqtt_str(topic, &mut body)?;
    body.extend_from_slice(&packet_id.to_be_bytes());
    // MQTT 5.0 Properties: 0x02 = Message Expiry Interval (u32 BE)
    body.push(5);
    body.push(0x02);
    body.extend_from_slice(&expiry_secs.to_be_bytes());
    body.extend_from_slice(payload);

    let mut pkt = Vec::with_capacity(1 + 4 + body.len());
    // PUBLISH (0x30) | QoS 1 (0x02) | RETAIN (0x01) = 0x33
    pkt.push(0x33);
    encode_mqtt_varint(body.len(), &mut pkt);
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

async fn read_mqtt_packet<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(u8, Vec<u8>), NtfyPublishError> {
    let mut head = [0u8; 1];
    reader
        .read_exact(&mut head)
        .await
        .map_err(|e| NtfyPublishError::Transient {
            message: format!("MQTT read header failed: {e}"),
            retry_after_secs: None,
        })?;
    let mut remaining_len: usize = 0;
    let mut multiplier: usize = 1;
    for i in 0..4 {
        let mut b = [0u8; 1];
        reader
            .read_exact(&mut b)
            .await
            .map_err(|e| NtfyPublishError::Transient {
                message: format!("MQTT read remaining length failed: {e}"),
                retry_after_secs: None,
            })?;
        remaining_len += usize::from(b[0] & 0x7f) * multiplier;
        if (b[0] & 0x80) == 0 {
            break;
        }
        if i == 3 {
            return Err(NtfyPublishError::Transient {
                message: "MQTT broker returned malformed remaining length".to_string(),
                retry_after_secs: None,
            });
        }
        multiplier *= 128;
    }
    if remaining_len > MAX_MQTT_INBOUND_PACKET_BYTES {
        return Err(NtfyPublishError::Transient {
            message: format!("MQTT inbound packet too large ({remaining_len} bytes)"),
            retry_after_secs: None,
        });
    }
    let mut body = vec![0u8; remaining_len];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|e| NtfyPublishError::Transient {
            message: format!("MQTT read body failed: {e}"),
            retry_after_secs: None,
        })?;
    Ok((head[0], body))
}

fn generate_mqtt_client_id(prefix: &str) -> String {
    let mut rand_bytes = [0u8; 6];
    let _ = getrandom::fill(&mut rand_bytes);
    let mut id = String::with_capacity(prefix.len() + 12);
    id.push_str(prefix);
    for b in rand_bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut id, "{b:02x}");
    }
    id
}

fn decode_mqtt_varint_slice(buf: &[u8], off: usize) -> Option<(usize, usize)> {
    let mut multiplier: usize = 1;
    let mut val: usize = 0;
    let mut idx = off;
    for _ in 0..4 {
        let b = *buf.get(idx)?;
        idx += 1;
        val += usize::from(b & 0x7f) * multiplier;
        if (b & 0x80) == 0 {
            return Some((val, idx));
        }
        multiplier *= 128;
    }
    None
}

async fn run_mqtt5_responder_loop(
    broker_addr: String,
    identity: FixedUrlIdentity,
    mut target_rx: watch::Receiver<Option<NtfySyncTarget>>,
    connect_timeout: Duration,
    _on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync>,
) {
    let Ok((host, port)) = parse_mqtt_broker_addr(&broker_addr) else {
        tracing::warn!(addr = %broker_addr, "invalid MQTT responder broker address");
        return;
    };
    let Ok(server_name) = parse_server_name(&host) else {
        tracing::warn!(host = %host, "invalid MQTT responder TLS server name");
        return;
    };

    let mut attempt: usize = 0;
    loop {
        if target_rx.borrow_and_update().is_none() {
            if target_rx.changed().await.is_err() {
                break;
            }
            attempt = 0;
            continue;
        }

        let connect_fut = async {
            let tcp = TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|e| format!("TCP connect failed: {e}"))?;
            let _ = tcp.set_nodelay(true);
            let connector = TlsConnector::from(HttpsNtfyPublisher::tls_config());
            connector
                .connect(server_name.clone(), tcp)
                .await
                .map_err(|e| format!("TLS handshake failed: {e}"))
        };

        let tls_res = tokio::select! {
            biased;
            changed = target_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                continue;
            }
            res = tokio::time::timeout(connect_timeout, connect_fut) => res,
        };

        let mut tls = match tls_res {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, host = %host, "EMQX MQTT responder connect failed");
                let delay = compute_retry_delay(
                    &NTFY_RETRY_BACKOFF_SECS
                        .iter()
                        .copied()
                        .map(Duration::from_secs)
                        .collect::<Vec<_>>(),
                    attempt,
                    None,
                );
                attempt = attempt.saturating_add(1);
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
                continue;
            }
            Err(_) => {
                tracing::debug!(host = %host, "EMQX MQTT responder connect timed out");
                let delay = compute_retry_delay(
                    &NTFY_RETRY_BACKOFF_SECS
                        .iter()
                        .copied()
                        .map(Duration::from_secs)
                        .collect::<Vec<_>>(),
                    attempt,
                    None,
                );
                attempt = attempt.saturating_add(1);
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
                continue;
            }
        };

        match serve_mqtt5_responder_over_stream(
            &mut tls,
            &identity,
            &mut target_rx,
            connect_timeout,
            MQTT_RESPONDER_PING_INTERVAL,
        )
        .await
        {
            Ok(ResponderExit::Shutdown) => break,
            Ok(ResponderExit::TargetCleared) => {
                attempt = 0;
                continue;
            }
            Ok(ResponderExit::Disconnected) | Err(_) => {
                let delay = compute_retry_delay(
                    &NTFY_RETRY_BACKOFF_SECS
                        .iter()
                        .copied()
                        .map(Duration::from_secs)
                        .collect::<Vec<_>>(),
                    attempt,
                    None,
                );
                attempt = attempt.saturating_add(1);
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
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ResponderExit {
    Shutdown,
    TargetCleared,
    Disconnected,
}

pub(crate) async fn serve_mqtt5_responder_over_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    identity: &FixedUrlIdentity,
    target_rx: &mut watch::Receiver<Option<NtfySyncTarget>>,
    handshake_timeout: Duration,
    ping_interval: Duration,
) -> Result<ResponderExit, NtfyPublishError> {
    let topic = identity.mqtt_topic();
    let req_topic = format!("{topic}/req");

    let handshake = async {
        let client_id = generate_mqtt_client_id("dorat-rsp-");
        let connect_pkt =
            build_mqtt5_connect_with_keepalive(&client_id, MQTT_RESPONDER_KEEPALIVE_SECS)?;
        stream
            .write_all(&connect_pkt)
            .await
            .map_err(|e| NtfyPublishError::Transient {
                message: format!("MQTT responder CONNECT write failed: {e}"),
                retry_after_secs: None,
            })?;
        stream.flush().await.map_err(|e| NtfyPublishError::Transient {
            message: format!("MQTT responder CONNECT flush failed: {e}"),
            retry_after_secs: None,
        })?;

        let (connack_head, connack_body) = read_mqtt_packet(stream).await?;
        if (connack_head >> 4) != 2 || connack_body.len() < 2 || connack_body[1] != 0 {
            return Err(NtfyPublishError::Transient {
                message: "MQTT responder CONNACK rejected".to_string(),
                retry_after_secs: None,
            });
        }

        let sub_pkt = build_mqtt5_subscribe(&req_topic, 1)?;
        stream
            .write_all(&sub_pkt)
            .await
            .map_err(|e| NtfyPublishError::Transient {
                message: format!("MQTT responder SUBSCRIBE write failed: {e}"),
                retry_after_secs: None,
            })?;
        stream.flush().await.map_err(|e| NtfyPublishError::Transient {
            message: format!("MQTT responder SUBSCRIBE flush failed: {e}"),
            retry_after_secs: None,
        })?;

        let (suback_head, suback_body) = read_mqtt_packet(stream).await?;
        if (suback_head >> 4) != 9 || suback_body.len() < 4 {
            return Err(NtfyPublishError::Transient {
                message: "MQTT responder SUBACK malformed".to_string(),
                retry_after_secs: None,
            });
        }
        let Some((props_len, next)) = decode_mqtt_varint_slice(&suback_body, 2) else {
            return Err(NtfyPublishError::Transient {
                message: "MQTT responder SUBACK properties malformed".to_string(),
                retry_after_secs: None,
            });
        };
        let rc = suback_body.get(next + props_len).copied().unwrap_or(0x80);
        if rc >= 0x80 {
            return Err(NtfyPublishError::Transient {
                message: format!("MQTT responder SUBSCRIBE rejected (0x{rc:02x})"),
                retry_after_secs: None,
            });
        }
        Ok(())
    };

    tokio::time::timeout(handshake_timeout, handshake)
        .await
        .map_err(|_| NtfyPublishError::Transient {
            message: "MQTT responder handshake timed out".to_string(),
            retry_after_secs: None,
        })??;

    let mut current_target = target_rx.borrow_and_update().clone();
    let mut last_reply: Option<std::time::Instant> = None;
    let mut awaiting_pingresp = false;
    let mut ping_tick = tokio::time::interval(ping_interval);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick.
    ping_tick.tick().await;

    loop {
        tokio::select! {
            biased;
            changed = target_rx.changed() => {
                if changed.is_err() {
                    let _ = stream.write_all(&[0xe0, 0x00]).await;
                    let _ = stream.flush().await;
                    let _ = stream.shutdown().await;
                    return Ok(ResponderExit::Shutdown);
                }
                current_target = target_rx.borrow_and_update().clone();
                if current_target.is_none() {
                    let _ = stream.write_all(&[0xe0, 0x00]).await;
                    let _ = stream.flush().await;
                    let _ = stream.shutdown().await;
                    return Ok(ResponderExit::TargetCleared);
                }
            }
            _ = ping_tick.tick() => {
                if awaiting_pingresp {
                    return Ok(ResponderExit::Disconnected);
                }
                if stream.write_all(&[0xc0, 0x00]).await.is_err() || stream.flush().await.is_err() {
                    return Ok(ResponderExit::Disconnected);
                }
                awaiting_pingresp = true;
            }
            pkt = read_mqtt_packet(stream) => {
                let Ok((head, _body)) = pkt else {
                    return Ok(ResponderExit::Disconnected);
                };
                match head >> 4 {
                    13 => {
                        awaiting_pingresp = false;
                    }
                    14 => {
                        return Ok(ResponderExit::Disconnected);
                    }
                    3 => {
                        // Discovery probe arrived on `dorat/fixed-url/<topic_id>/req`.
                        let now_inst = std::time::Instant::now();
                        if last_reply.is_some_and(|prev| now_inst.duration_since(prev) < MQTT_RESPONDER_MIN_REPLY_GAP) {
                            continue;
                        }
                        let Some(ref target) = current_target else {
                            continue;
                        };
                        let Ok(ann) = identity.sign_announcement(
                            &target.public_url,
                            &target.provider,
                            unix_now_secs(),
                        ) else {
                            continue;
                        };
                        let Ok(json) = serde_json::to_string(&ann) else {
                            continue;
                        };
                        let Ok(reply_pkt) = build_mqtt5_publish_qos0_retained(
                            &topic,
                            json.as_bytes(),
                            SIGNED_RECORD_TTL_SECS as u32,
                        ) else {
                            continue;
                        };
                        if stream.write_all(&reply_pkt).await.is_err()
                            || stream.flush().await.is_err()
                        {
                            return Ok(ResponderExit::Disconnected);
                        }
                        last_reply = Some(now_inst);
                    }
                    _ => {}
                }
            }
        }
    }
}

pub(crate) async fn publish_mqtt5_retained_over_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    topic: &str,
    payload: &[u8],
    expiry_secs: u32,
) -> Result<(), NtfyPublishError> {
    let client_id = generate_mqtt_client_id("dorat-pub-");
    let connect_pkt = build_mqtt5_connect(&client_id)?;
    stream
        .write_all(&connect_pkt)
        .await
        .map_err(|e| NtfyPublishError::Transient {
            message: format!("MQTT CONNECT write failed: {e}"),
            retry_after_secs: None,
        })?;
    stream.flush().await.map_err(|e| NtfyPublishError::Transient {
        message: format!("MQTT CONNECT flush failed: {e}"),
        retry_after_secs: None,
    })?;

    let (connack_head, connack_body) = read_mqtt_packet(stream).await?;
    if (connack_head >> 4) != 2 || connack_body.len() < 2 {
        return Err(NtfyPublishError::Transient {
            message: format!("MQTT expected CONNACK, got packet type {}", connack_head >> 4),
            retry_after_secs: None,
        });
    }
    let connack_rc = connack_body[1];
    if connack_rc != 0 {
        return Err(NtfyPublishError::Transient {
            message: format!("MQTT CONNACK rejected (reason code 0x{connack_rc:02x})"),
            retry_after_secs: None,
        });
    }

    let packet_id: u16 = 1;
    let publish_pkt = build_mqtt5_publish_retained(topic, payload, packet_id, expiry_secs)?;
    stream
        .write_all(&publish_pkt)
        .await
        .map_err(|e| NtfyPublishError::Transient {
            message: format!("MQTT PUBLISH write failed: {e}"),
            retry_after_secs: None,
        })?;
    stream.flush().await.map_err(|e| NtfyPublishError::Transient {
        message: format!("MQTT PUBLISH flush failed: {e}"),
        retry_after_secs: None,
    })?;

    let (puback_head, puback_body) = read_mqtt_packet(stream).await?;
    if (puback_head >> 4) != 4 || puback_body.len() < 2 {
        return Err(NtfyPublishError::Transient {
            message: format!("MQTT expected PUBACK, got packet type {}", puback_head >> 4),
            retry_after_secs: None,
        });
    }
    let ack_id = u16::from_be_bytes([puback_body[0], puback_body[1]]);
    if ack_id != packet_id {
        return Err(NtfyPublishError::Transient {
            message: format!("MQTT PUBACK packet id mismatch ({ack_id} != {packet_id})"),
            retry_after_secs: None,
        });
    }
    // In MQTT 5.0, omitted reason code implies 0x00 (Success); 0x10 is "No matching subscribers"
    // (normal when storing a retained message). Any code >= 0x80 is a failure.
    let puback_rc = puback_body.get(2).copied().unwrap_or(0x00);
    if puback_rc >= 0x80 {
        return Err(NtfyPublishError::Transient {
            message: format!("MQTT PUBACK rejected (reason code 0x{puback_rc:02x})"),
            retry_after_secs: None,
        });
    }

    // Best-effort clean DISCONNECT (0xe0 0x00) and stream shutdown.
    let _ = stream.write_all(&[0xe0, 0x00]).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
    Ok(())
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
    fn test_parse_mqtt_broker_addr_cases() {
        assert_eq!(
            parse_mqtt_broker_addr("broker.emqx.io:8883").unwrap(),
            ("broker.emqx.io".to_string(), 8883)
        );
        assert_eq!(
            parse_mqtt_broker_addr("mqtts://broker.emqx.io:8883").unwrap(),
            ("broker.emqx.io".to_string(), 8883)
        );
        assert_eq!(
            parse_mqtt_broker_addr("broker.emqx.io").unwrap(),
            ("broker.emqx.io".to_string(), 8883)
        );
        assert_eq!(
            parse_mqtt_broker_addr("[::1]:8884").unwrap(),
            ("::1".to_string(), 8884)
        );
        assert!(parse_mqtt_broker_addr("").is_err());
        assert!(parse_mqtt_broker_addr("broker.emqx.io:0").is_err());
        assert!(parse_mqtt_broker_addr("broker.emqx.io:8883/mqtt").is_err());
        assert!(parse_mqtt_broker_addr("user:pass@broker.emqx.io:8883").is_err());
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

    #[tokio::test]
    async fn test_mqtt5_retained_publish_stream_roundtrip_and_errors() {
        // 1. Happy path with PUBACK reason code 0x10 (No matching subscribers)
        let (mut client, mut broker) = tokio::io::duplex(4096);
        let broker_task = tokio::spawn(async move {
            let (h1, b1) = read_mqtt_packet(&mut broker).await.unwrap();
            assert_eq!(h1, 0x10, "expected CONNECT");
            // Protocol name "MQTT" + level 5 + CleanStart 0x02
            assert_eq!(&b1[..8], &[0, 4, b'M', b'Q', b'T', b'T', 5, 0x02]);
            // Reply CONNACK Success
            broker
                .write_all(&[0x20, 0x03, 0x00, 0x00, 0x00])
                .await
                .unwrap();

            let (h2, b2) = read_mqtt_packet(&mut broker).await.unwrap();
            assert_eq!(h2, 0x33, "expected PUBLISH QoS1 + RETAIN");
            let tlen = u16::from_be_bytes([b2[0], b2[1]]) as usize;
            let topic = std::str::from_utf8(&b2[2..2 + tlen]).unwrap();
            assert_eq!(topic, "dorat/fixed-url/dorat-0123456789abcdef0123456789abcdef");
            let pos = 2 + tlen;
            let pkt_id = u16::from_be_bytes([b2[pos], b2[pos + 1]]);
            assert_eq!(pkt_id, 1);
            // Properties: len=5, id=0x02 (Message Expiry Interval), u32=7200
            assert_eq!(b2[pos + 2], 5);
            assert_eq!(b2[pos + 3], 0x02);
            let expiry = u32::from_be_bytes([
                b2[pos + 4],
                b2[pos + 5],
                b2[pos + 6],
                b2[pos + 7],
            ]);
            assert_eq!(expiry, 7200);
            assert_eq!(&b2[pos + 8..], br#"{"v":1,"ok":true}"#);

            // Reply PUBACK with reason code 0x10 (No matching subscribers — valid success)
            broker
                .write_all(&[0x40, 0x04, 0x00, 0x01, 0x10, 0x00])
                .await
                .unwrap();

            let (h3, b3) = read_mqtt_packet(&mut broker).await.unwrap();
            assert_eq!(h3, 0xe0, "expected DISCONNECT");
            assert!(b3.is_empty());
        });

        publish_mqtt5_retained_over_stream(
            &mut client,
            "dorat/fixed-url/dorat-0123456789abcdef0123456789abcdef",
            br#"{"v":1,"ok":true}"#,
            7200,
        )
        .await
        .expect("MQTT5 retained publish should succeed");
        broker_task.await.unwrap();

        // 2. Rejected PUBACK (>= 0x80) returns transient error
        let (mut client2, mut broker2) = tokio::io::duplex(4096);
        let broker_task2 = tokio::spawn(async move {
            let _ = read_mqtt_packet(&mut broker2).await.unwrap();
            broker2
                .write_all(&[0x20, 0x03, 0x00, 0x00, 0x00])
                .await
                .unwrap();
            let _ = read_mqtt_packet(&mut broker2).await.unwrap();
            broker2
                .write_all(&[0x40, 0x04, 0x00, 0x01, 0x87, 0x00]) // 0x87 Not Authorized
                .await
                .unwrap();
        });
        let err = publish_mqtt5_retained_over_stream(&mut client2, "dorat/fixed-url/t", b"{}", 60)
            .await
            .unwrap_err();
        assert!(err.is_transient());
        assert!(err.message().contains("0x87"));
        broker_task2.await.unwrap();
    }

    #[tokio::test]
    async fn test_mqtt5_responder_answers_discovery_probe_with_signed_announcement() {
        use dorat_core::fixed_url::{SignedTunnelAnnouncement, verify_announcement};

        let id = FixedUrlIdentity::generate().unwrap();
        let expected_topic = id.mqtt_topic();
        let expected_req_topic = format!("{expected_topic}/req");
        let (target_tx, mut target_rx) = watch::channel(Some(NtfySyncTarget {
            public_url: "https://live-responder.tunl.online".to_string(),
            provider: "tunl.online".to_string(),
        }));

        let (mut client, mut broker) = tokio::io::duplex(8192);
        let id_clone = id.clone();
        let responder = tokio::spawn(async move {
            serve_mqtt5_responder_over_stream(
                &mut client,
                &id_clone,
                &mut target_rx,
                Duration::from_secs(5),
                Duration::from_secs(30),
            )
            .await
        });

        // 1. Expect CONNECT -> reply CONNACK
        let (h1, _) = read_mqtt_packet(&mut broker).await.unwrap();
        assert_eq!(h1, 0x10);
        broker
            .write_all(&[0x20, 0x03, 0x00, 0x00, 0x00])
            .await
            .unwrap();

        // 2. Expect SUBSCRIBE dorat/fixed-url/<topic_id>/req -> reply SUBACK
        let (h2, b2) = read_mqtt_packet(&mut broker).await.unwrap();
        assert_eq!(h2, 0x82);
        let tlen = u16::from_be_bytes([b2[3], b2[4]]) as usize;
        assert_eq!(
            std::str::from_utf8(&b2[5..5 + tlen]).unwrap(),
            expected_req_topic
        );
        broker
            .write_all(&[0x90, 0x04, 0x00, 0x01, 0x00, 0x00])
            .await
            .unwrap();

        // 3. Deliver browser discovery probe "?" on /req -> expect signed PUBLISH on topic
        let probe = build_mqtt5_publish_qos0_retained(&expected_req_topic, b"?", 60).unwrap();
        broker.write_all(&probe).await.unwrap();

        let (h3, b3) = read_mqtt_packet(&mut broker).await.unwrap();
        assert_eq!(h3, 0x31, "expected QoS0 RETAIN PUBLISH reply");
        let rtlen = u16::from_be_bytes([b3[0], b3[1]]) as usize;
        assert_eq!(
            std::str::from_utf8(&b3[2..2 + rtlen]).unwrap(),
            expected_topic
        );
        let props_off = 2 + rtlen;
        let (props_len, next) = decode_mqtt_varint_slice(&b3, props_off).unwrap();
        let payload_str = std::str::from_utf8(&b3[next + props_len..]).unwrap();
        let ann: SignedTunnelAnnouncement = serde_json::from_str(payload_str).unwrap();
        assert_eq!(
            verify_announcement(&ann, &id.topic_id, &id.ed25519_public_key_b64, unix_now_secs())
                .unwrap(),
            "https://live-responder.tunl.online:443"
        );

        // 4. Clearing target sends DISCONNECT and exits cleanly with TargetCleared.
        let _ = target_tx.send(None);
        let (h4, _) = read_mqtt_packet(&mut broker).await.unwrap();
        assert_eq!(h4, 0xe0);
        assert_eq!(responder.await.unwrap().unwrap(), ResponderExit::TargetCleared);
    }
}
