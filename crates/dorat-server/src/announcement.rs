//! Neutral **Endpoint Announcement** channel seam with `ntfy2.com` HTTPS (primary)
//! and EMQX MQTT 5.0 over TLS (backup) adapters.

use std::collections::VecDeque;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use dorat_core::fixed_url::{
    DEFAULT_MQTT_BROKER_TLS_ADDR, DEFAULT_NTFY_BASE_URL, FixedUrlIdentity, MQTT_TOPIC_PREFIX,
    NTFY_REFRESH_INTERVAL_SECS, SIGNED_RECORD_TTL_SECS, SignedTunnelAnnouncement,
    normalize_ntfy_base_url,
};
use dorat_core::protocol::{TunnelLogEntry, TunnelLogLevel};
use http::{HeaderMap, Method, Request, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;

use crate::mqtt5::{
    self, DISCONNECT_PACKET, MqttReadError, PINGREQ_PACKET, PKT_DISCONNECT, PKT_PINGRESP,
    PKT_PUBLISH,
};
use crate::remote_access::unix_now_secs;

/// Capped exponential retry backoff schedule (`2s -> 5s -> 15s -> 60s`).
pub const ANNOUNCEMENT_RETRY_BACKOFF_SECS: &[u64] = &[2, 5, 15, 60];

const DEFAULT_PUBLISH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RETRY_AFTER_SECS: u64 = 3600;
const MAX_ERROR_BODY_BYTES: usize = 512;
const MQTT_DEFAULT_TLS_PORT: u16 = 8883;
const MQTT_RESPONDER_KEEPALIVE_SECS: u16 = 60;
const MQTT_RESPONDER_PING_INTERVAL: Duration = Duration::from_secs(45);
const MQTT_RESPONDER_MIN_REPLY_GAP: Duration = Duration::from_millis(250);

/// Error returned when publishing a signed **Endpoint Announcement** to a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryPublishError {
    /// Transient failure (network error, timeout, HTTP 429, or HTTP 5xx).
    Transient {
        message: String,
        retry_after_secs: Option<u64>,
    },
    /// Non-retryable failure (invalid URL, signing error, or HTTP 3xx/4xx except 429).
    Permanent { message: String },
}

impl DiscoveryPublishError {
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

impl std::fmt::Display for DiscoveryPublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for DiscoveryPublishError {}

/// Active connected **Tunnel** endpoint to sign and publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnouncementTarget {
    pub public_url: String,
    pub provider: String,
}

/// Neutral async seam for publishing signed **Endpoint Announcements**.
pub trait AnnouncementChannel: Send + Sync + 'static {
    fn publish(
        &self,
        signed: &SignedTunnelAnnouncement,
    ) -> Pin<Box<dyn Future<Output = Result<(), DiscoveryPublishError>> + Send + '_>>;

    /// Persistent live-probe responder; default `None`.
    fn run_responder(
        &self,
        _identity: FixedUrlIdentity,
        _target_rx: watch::Receiver<Option<AnnouncementTarget>>,
    ) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        None
    }
}

/// Primary/backup channel pair preserved because retry decisions and log text distinguish them.
#[derive(Clone)]
pub struct AnnouncementChannels {
    pub primary: Arc<dyn AnnouncementChannel>,
    pub backup: Option<Arc<dyn AnnouncementChannel>>,
}

impl Default for AnnouncementChannels {
    fn default() -> Self {
        Self {
            primary: Arc::new(HttpsNtfyChannel::default()),
            backup: Some(Arc::new(Mqtt5TlsChannel::default())),
        }
    }
}

/// Timing configuration for [`EndpointAnnouncementHandle`].
#[derive(Debug, Clone)]
pub struct AnnouncementConfig {
    pub refresh_interval: Duration,
    pub retry_backoff: Vec<Duration>,
}

impl Default for AnnouncementConfig {
    fn default() -> Self {
        Self {
            refresh_interval: Duration::from_secs(NTFY_REFRESH_INTERVAL_SECS),
            retry_backoff: ANNOUNCEMENT_RETRY_BACKOFF_SECS
                .iter()
                .copied()
                .map(Duration::from_secs)
                .collect(),
        }
    }
}

fn shared_tls_config() -> Arc<ClientConfig> {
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

/// Production primary adapter publishing signed JSON over HTTPS POST to `ntfy`.
#[derive(Debug, Clone)]
pub struct HttpsNtfyChannel {
    base_url: String,
    timeout: Duration,
}

impl Default for HttpsNtfyChannel {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_NTFY_BASE_URL.to_string(),
            timeout: DEFAULT_PUBLISH_TIMEOUT,
        }
    }
}

impl HttpsNtfyChannel {
    pub fn new(base_url: impl Into<String>, timeout: Duration) -> Self {
        Self {
            base_url: base_url.into(),
            timeout,
        }
    }
}

impl AnnouncementChannel for HttpsNtfyChannel {
    fn publish(
        &self,
        signed: &SignedTunnelAnnouncement,
    ) -> Pin<Box<dyn Future<Output = Result<(), DiscoveryPublishError>> + Send + '_>> {
        let base_url = self.base_url.clone();
        let timeout = self.timeout;
        let topic = signed.topic.clone();
        let body_res = serde_json::to_string(signed).map_err(|e| DiscoveryPublishError::Permanent {
            message: format!("Fixed URL serialization failed: {e}"),
        });
        Box::pin(async move {
            let base = normalize_ntfy_base_url(&base_url).map_err(|e| {
                DiscoveryPublishError::Permanent {
                    message: e.to_string(),
                }
            })?;
            let publish_url = format!("{base}/{topic}");
            let body = body_res?;
            let target = parse_https_publish_url(&publish_url)?;
            let run = async {
                let tcp = TcpStream::connect((target.host.as_str(), target.port))
                    .await
                    .map_err(|e| DiscoveryPublishError::Transient {
                        message: format!("ntfy connect failed: {e}"),
                        retry_after_secs: None,
                    })?;
                let _ = tcp.set_nodelay(true);

                let server_name = parse_server_name(&target.host).map_err(|msg| {
                    DiscoveryPublishError::Permanent {
                        message: msg.to_string(),
                    }
                })?;
                let connector = TlsConnector::from(shared_tls_config());
                let tls = connector.connect(server_name, tcp).await.map_err(|e| {
                    DiscoveryPublishError::Transient {
                        message: format!("ntfy TLS handshake failed: {e}"),
                        retry_after_secs: None,
                    }
                })?;

                publish_ntfy_over_stream(tls, &target.path, &target.host_header, body).await
            };

            match tokio::time::timeout(timeout, run).await {
                Ok(res) => res,
                Err(_) => Err(DiscoveryPublishError::Transient {
                    message: format!("ntfy publish timed out after {}s", timeout.as_secs()),
                    retry_after_secs: None,
                }),
            }
        })
    }
}

pub(crate) async fn publish_ntfy_over_stream<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: S,
    path: &str,
    host_header: &str,
    body: String,
) -> Result<(), DiscoveryPublishError> {
    let (mut sender, conn) =
        http1::handshake(TokioIo::new(io))
            .await
            .map_err(|e| DiscoveryPublishError::Transient {
                message: format!("ntfy HTTP handshake failed: {e}"),
                retry_after_secs: None,
            })?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::debug!(error = %e, "ntfy HTTP/1 connection closed");
        }
    });

    let req = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::HOST, host_header)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CONTENT_LENGTH, body.len())
        .header(
            header::USER_AGENT,
            format!("dorat/{}", dorat_core::DORAT_BUILD_VERSION),
        )
        .header(header::CONNECTION, "close")
        .body(Full::new(Bytes::from(body)))
        .map_err(|e| DiscoveryPublishError::Permanent {
            message: format!("failed to build ntfy request: {e}"),
        })?;

    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| DiscoveryPublishError::Transient {
            message: format!("ntfy request failed: {e}"),
            retry_after_secs: None,
        })?;

    let status = resp.status();
    let retry_after_secs = parse_retry_after_secs(resp.headers());

    if status.is_success() {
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
        Err(DiscoveryPublishError::Transient {
            message: detail,
            retry_after_secs,
        })
    } else {
        Err(DiscoveryPublishError::Permanent { message: detail })
    }
}

/// Production backup adapter publishing retained MQTT 5.0 announcements over TLS.
#[derive(Debug, Clone)]
pub struct Mqtt5TlsChannel {
    broker_addr: String,
    timeout: Duration,
}

impl Default for Mqtt5TlsChannel {
    fn default() -> Self {
        Self {
            broker_addr: DEFAULT_MQTT_BROKER_TLS_ADDR.to_string(),
            timeout: DEFAULT_PUBLISH_TIMEOUT,
        }
    }
}

impl Mqtt5TlsChannel {
    pub fn new(broker_addr: impl Into<String>, timeout: Duration) -> Self {
        Self {
            broker_addr: broker_addr.into(),
            timeout,
        }
    }

    pub async fn publish_retained(
        &self,
        topic: &str,
        payload: &[u8],
        expiry_secs: u32,
    ) -> Result<(), DiscoveryPublishError> {
        let timeout = self.timeout;
        let (host, port) = parse_mqtt_broker_addr(&self.broker_addr)?;
        let run = async {
            let tcp = TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|e| DiscoveryPublishError::Transient {
                    message: format!("MQTT connect failed ({host}:{port}): {e}"),
                    retry_after_secs: None,
                })?;
            let _ = tcp.set_nodelay(true);

            let server_name = parse_server_name(&host).map_err(|msg| {
                DiscoveryPublishError::Permanent {
                    message: msg.to_string(),
                }
            })?;
            let connector = TlsConnector::from(shared_tls_config());
            let mut tls = connector.connect(server_name, tcp).await.map_err(|e| {
                DiscoveryPublishError::Transient {
                    message: format!("MQTT TLS handshake failed ({host}:{port}): {e}"),
                    retry_after_secs: None,
                }
            })?;

            publish_mqtt5_retained_over_stream(&mut tls, topic, payload, expiry_secs).await
        };

        match tokio::time::timeout(timeout, run).await {
            Ok(res) => res,
            Err(_) => Err(DiscoveryPublishError::Transient {
                message: format!("MQTT publish timed out after {}s", timeout.as_secs()),
                retry_after_secs: None,
            }),
        }
    }
}

impl AnnouncementChannel for Mqtt5TlsChannel {
    fn publish(
        &self,
        signed: &SignedTunnelAnnouncement,
    ) -> Pin<Box<dyn Future<Output = Result<(), DiscoveryPublishError>> + Send + '_>> {
        let topic = format!("{MQTT_TOPIC_PREFIX}{}", signed.topic);
        let payload_res =
            serde_json::to_string(signed).map_err(|e| DiscoveryPublishError::Permanent {
                message: format!("Fixed URL serialization failed: {e}"),
            });
        Box::pin(async move {
            let payload = payload_res?;
            self.publish_retained(&topic, payload.as_bytes(), SIGNED_RECORD_TTL_SECS as u32)
                .await
        })
    }

    fn run_responder(
        &self,
        identity: FixedUrlIdentity,
        target_rx: watch::Receiver<Option<AnnouncementTarget>>,
    ) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        if self.broker_addr.trim().is_empty() {
            return None;
        }
        let broker_addr = self.broker_addr.clone();
        let timeout = self.timeout;
        Some(Box::pin(run_mqtt5_responder_loop(
            broker_addr,
            identity,
            target_rx,
            timeout,
        )))
    }
}

/// Recorded call captured by [`MockAnnouncementChannel`].
#[derive(Debug, Clone)]
pub struct RecordedAnnouncement {
    pub announcement: SignedTunnelAnnouncement,
    pub at: tokio::time::Instant,
}

/// Reusable test adapter for [`AnnouncementChannel`].
pub struct MockAnnouncementChannel {
    records: Mutex<Vec<RecordedAnnouncement>>,
    failures: Mutex<VecDeque<DiscoveryPublishError>>,
    responder_enabled: AtomicBool,
    responder_starts: Arc<AtomicUsize>,
    responder_active: Arc<AtomicUsize>,
}

impl MockAnnouncementChannel {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            records: Mutex::new(Vec::new()),
            failures: Mutex::new(VecDeque::new()),
            responder_enabled: AtomicBool::new(false),
            responder_starts: Arc::new(AtomicUsize::new(0)),
            responder_active: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn with_responder() -> Arc<Self> {
        let ch = Self::new();
        ch.responder_enabled.store(true, Ordering::Release);
        ch
    }

    pub fn queue_failure(&self, err: DiscoveryPublishError) {
        self.failures.lock().unwrap().push_back(err);
    }

    pub fn records(&self) -> Vec<RecordedAnnouncement> {
        self.records.lock().unwrap().clone()
    }

    pub fn responder_starts(&self) -> usize {
        self.responder_starts.load(Ordering::Acquire)
    }

    pub fn responder_active(&self) -> usize {
        self.responder_active.load(Ordering::Acquire)
    }
}

struct ActiveResponderGuard(Arc<AtomicUsize>);

impl Drop for ActiveResponderGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl AnnouncementChannel for MockAnnouncementChannel {
    fn publish(
        &self,
        signed: &SignedTunnelAnnouncement,
    ) -> Pin<Box<dyn Future<Output = Result<(), DiscoveryPublishError>> + Send + '_>> {
        self.records.lock().unwrap().push(RecordedAnnouncement {
            announcement: signed.clone(),
            at: tokio::time::Instant::now(),
        });
        let next_err = self.failures.lock().unwrap().pop_front();
        Box::pin(async move {
            if let Some(err) = next_err {
                Err(err)
            } else {
                Ok(())
            }
        })
    }

    fn run_responder(
        &self,
        _identity: FixedUrlIdentity,
        _target_rx: watch::Receiver<Option<AnnouncementTarget>>,
    ) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        if !self.responder_enabled.load(Ordering::Acquire) {
            return None;
        }
        let starts = Arc::clone(&self.responder_starts);
        let active = Arc::clone(&self.responder_active);
        Some(Box::pin(async move {
            starts.fetch_add(1, Ordering::AcqRel);
            active.fetch_add(1, Ordering::AcqRel);
            let _guard = ActiveResponderGuard(active);
            std::future::pending::<()>().await;
        }))
    }
}

/// Owns the background **Endpoint Announcement** publish loop and optional backup responder task.
pub struct EndpointAnnouncementHandle {
    target_tx: watch::Sender<Option<AnnouncementTarget>>,
    task: Option<JoinHandle<()>>,
    responder_task: Option<JoinHandle<()>>,
}

impl EndpointAnnouncementHandle {
    pub fn spawn(
        identity: FixedUrlIdentity,
        channels: AnnouncementChannels,
        cfg: AnnouncementConfig,
        on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync>,
    ) -> Self {
        let (target_tx, target_rx) = watch::channel(None);
        let responder_task = channels
            .backup
            .as_ref()
            .and_then(|backup| backup.run_responder(identity.clone(), target_tx.subscribe()))
            .map(tokio::spawn);
        let task = tokio::spawn(run_announcement_loop(
            identity,
            channels,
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

    pub fn update_target(&self, target: Option<AnnouncementTarget>) {
        self.target_tx.send_if_modified(|current| {
            if *current != target {
                *current = target;
                true
            } else {
                false
            }
        });
    }

    pub fn stop(&mut self) {
        let _ = self.target_tx.send(None);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(task) = self.responder_task.take() {
            task.abort();
        }
    }
}

impl Drop for EndpointAnnouncementHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run_announcement_loop(
    identity: FixedUrlIdentity,
    channels: AnnouncementChannels,
    cfg: AnnouncementConfig,
    mut target_rx: watch::Receiver<Option<AnnouncementTarget>>,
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

        let primary_fut = channels.primary.publish(&announcement);
        let backup_fut = async {
            match channels.backup.as_ref() {
                Some(backup) => Some(backup.publish(&announcement).await),
                None => None,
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
                if !wait_for_target_or_delay(&mut target_rx, cfg.refresh_interval, &mut attempt).await {
                    break;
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
                if !wait_for_target_or_delay(&mut target_rx, cfg.refresh_interval, &mut attempt).await {
                    break;
                }
            }
            (Ok(()), Some(Err(backup_err))) => {
                attempt = 0;
                emit_log(
                    &on_log,
                    TunnelLogLevel::Warn,
                    format!("EMQX MQTT backup sync failed: {}", backup_err.message()),
                );
                emit_log(
                    &on_log,
                    TunnelLogLevel::Info,
                    format!("Synced fixed URL address ({})", target.provider),
                );
                if !wait_for_target_or_delay(&mut target_rx, cfg.refresh_interval, &mut attempt).await {
                    break;
                }
            }
            (Err(primary_err), Some(Ok(()))) => {
                attempt = 0;
                emit_log(
                    &on_log,
                    TunnelLogLevel::Warn,
                    format!(
                        "Endpoint announcement via ntfy failed ({}); using EMQX MQTT backup",
                        primary_err.message()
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
                if !wait_for_target_or_delay(&mut target_rx, cfg.refresh_interval, &mut attempt).await {
                    break;
                }
            }
            (Err(primary_err), backup_err_opt) => {
                let backup_err = backup_err_opt.and_then(Result::err);
                let is_transient = primary_err.is_transient()
                    || backup_err
                        .as_ref()
                        .is_some_and(DiscoveryPublishError::is_transient);
                let combined_msg = match &backup_err {
                    Some(me) => format!(
                        "{}; EMQX MQTT backup: {}",
                        primary_err.message(),
                        me.message()
                    ),
                    None => primary_err.message().to_string(),
                };
                if is_transient {
                    let retry_after = primary_err.retry_after_secs().or_else(|| {
                        backup_err
                            .as_ref()
                            .and_then(DiscoveryPublishError::retry_after_secs)
                    });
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
                    if !wait_for_target_or_delay(&mut target_rx, delay, &mut attempt).await {
                        break;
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
        return Duration::from_secs(ANNOUNCEMENT_RETRY_BACKOFF_SECS[0]);
    }
    backoff[attempt.min(backoff.len() - 1)]
}

async fn wait_for_target_or_delay(
    target_rx: &mut watch::Receiver<Option<AnnouncementTarget>>,
    delay: Duration,
    attempt: &mut usize,
) -> bool {
    tokio::select! {
        biased;
        changed = target_rx.changed() => {
            if changed.is_err() {
                return false;
            }
            *attempt = 0;
        }
        _ = tokio::time::sleep(delay) => {}
    }
    true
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

/// Parses `host`, `[ipv6]`, `host:port`, or `[ipv6]:port` authority strings.
fn parse_authority_host_port<'a>(
    authority: &'a str,
    default_port: u16,
    label: &str,
) -> Result<(&'a str, u16, bool), DiscoveryPublishError> {
    let (host, port, bracketed) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return Err(DiscoveryPublishError::Permanent {
                message: format!("{label} has unclosed IPv6 literal"),
            });
        };
        let host = &after_open[..close];
        let tail = &after_open[close + 1..];
        let port = if tail.is_empty() {
            default_port
        } else if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| DiscoveryPublishError::Permanent {
                    message: format!("{label} has invalid port"),
                })?
        } else {
            return Err(DiscoveryPublishError::Permanent {
                message: format!("{label} authority is invalid"),
            });
        };
        (host, port, true)
    } else if let Some((h, p_str)) = authority.split_once(':') {
        let port = p_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| DiscoveryPublishError::Permanent {
                message: format!("{label} has invalid port"),
            })?;
        (h, port, false)
    } else {
        (authority, default_port, false)
    };

    if host.is_empty() {
        return Err(DiscoveryPublishError::Permanent {
            message: format!("{label} host is empty"),
        });
    }
    Ok((host, port, bracketed))
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedHttpsTarget {
    host: String,
    port: u16,
    path: String,
    host_header: String,
}

fn parse_https_publish_url(raw: &str) -> Result<ParsedHttpsTarget, DiscoveryPublishError> {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err(DiscoveryPublishError::Permanent {
            message: "ntfy publish URL must use https://".to_string(),
        });
    };
    if rest.contains('?')
        || rest.contains('#')
        || rest
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(DiscoveryPublishError::Permanent {
            message: "ntfy publish URL contains forbidden characters".to_string(),
        });
    }

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(DiscoveryPublishError::Permanent {
            message: "ntfy publish URL authority is invalid".to_string(),
        });
    }

    let (host, port, bracketed) = parse_authority_host_port(authority, 443, "ntfy publish URL")?;
    let host_header = match (bracketed, port == 443) {
        (true, true) => format!("[{host}]"),
        (true, false) => format!("[{host}]:{port}"),
        (false, true) => host.to_string(),
        (false, false) => format!("{host}:{port}"),
    };

    Ok(ParsedHttpsTarget {
        host: host.to_string(),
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

pub(crate) fn parse_retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
}

fn parse_mqtt_broker_addr(raw: &str) -> Result<(String, u16), DiscoveryPublishError> {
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
        return Err(DiscoveryPublishError::Permanent {
            message: format!("invalid MQTT broker address '{raw}'"),
        });
    }
    let (host, port, _) =
        parse_authority_host_port(authority, MQTT_DEFAULT_TLS_PORT, "MQTT broker address")?;
    Ok((host.to_string(), port))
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

fn map_mqtt_read_err(err: MqttReadError) -> DiscoveryPublishError {
    let message = match err {
        MqttReadError::Io(msg) => msg,
        MqttReadError::MalformedRemainingLength => {
            "MQTT broker returned malformed remaining length".to_string()
        }
        MqttReadError::PacketTooLarge(len) => {
            format!("MQTT inbound packet too large ({len} bytes)")
        }
    };
    DiscoveryPublishError::Transient {
        message,
        retry_after_secs: None,
    }
}

async fn run_mqtt5_responder_loop(
    broker_addr: String,
    identity: FixedUrlIdentity,
    mut target_rx: watch::Receiver<Option<AnnouncementTarget>>,
    connect_timeout: Duration,
) {
    let Ok((host, port)) = parse_mqtt_broker_addr(&broker_addr) else {
        tracing::warn!(addr = %broker_addr, "invalid MQTT responder broker address");
        return;
    };
    let Ok(server_name) = parse_server_name(&host) else {
        tracing::warn!(host = %host, "invalid MQTT responder TLS server name");
        return;
    };

    let backoff: Vec<Duration> = ANNOUNCEMENT_RETRY_BACKOFF_SECS
        .iter()
        .copied()
        .map(Duration::from_secs)
        .collect();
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
            let connector = TlsConnector::from(shared_tls_config());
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
                let delay = compute_retry_delay(&backoff, attempt, None);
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
                let delay = compute_retry_delay(&backoff, attempt, None);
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
                let delay = compute_retry_delay(&backoff, attempt, None);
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
    target_rx: &mut watch::Receiver<Option<AnnouncementTarget>>,
    handshake_timeout: Duration,
    ping_interval: Duration,
) -> Result<ResponderExit, DiscoveryPublishError> {
    let topic = identity.mqtt_topic();
    let req_topic = format!("{topic}/req");

    let handshake = async {
        let client_id = generate_mqtt_client_id("dorat-rsp-");
        let connect_pkt = mqtt5::encode_connect(&client_id, MQTT_RESPONDER_KEEPALIVE_SECS)
            .map_err(|e| DiscoveryPublishError::Permanent {
                message: e.to_string(),
            })?;
        stream
            .write_all(&connect_pkt)
            .await
            .map_err(|e| DiscoveryPublishError::Transient {
                message: format!("MQTT responder CONNECT write failed: {e}"),
                retry_after_secs: None,
            })?;
        stream.flush().await.map_err(|e| DiscoveryPublishError::Transient {
            message: format!("MQTT responder CONNECT flush failed: {e}"),
            retry_after_secs: None,
        })?;

        let (connack_head, connack_body) =
            mqtt5::read_packet(stream).await.map_err(map_mqtt_read_err)?;
        mqtt5::decode_connack(connack_head, &connack_body).map_err(|message| {
            DiscoveryPublishError::Transient {
                message,
                retry_after_secs: None,
            }
        })?;

        let sub_pkt =
            mqtt5::encode_subscribe(&req_topic, 1).map_err(|e| DiscoveryPublishError::Permanent {
                message: e.to_string(),
            })?;
        stream
            .write_all(&sub_pkt)
            .await
            .map_err(|e| DiscoveryPublishError::Transient {
                message: format!("MQTT responder SUBSCRIBE write failed: {e}"),
                retry_after_secs: None,
            })?;
        stream.flush().await.map_err(|e| DiscoveryPublishError::Transient {
            message: format!("MQTT responder SUBSCRIBE flush failed: {e}"),
            retry_after_secs: None,
        })?;

        let (suback_head, suback_body) =
            mqtt5::read_packet(stream).await.map_err(map_mqtt_read_err)?;
        mqtt5::decode_suback(suback_head, &suback_body).map_err(|message| {
            DiscoveryPublishError::Transient {
                message,
                retry_after_secs: None,
            }
        })?;
        Ok(())
    };

    tokio::time::timeout(handshake_timeout, handshake)
        .await
        .map_err(|_| DiscoveryPublishError::Transient {
            message: "MQTT responder handshake timed out".to_string(),
            retry_after_secs: None,
        })??;

    let mut current_target = target_rx.borrow_and_update().clone();
    let mut last_reply: Option<std::time::Instant> = None;
    let mut awaiting_pingresp = false;
    let mut ping_tick = tokio::time::interval(ping_interval);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_tick.tick().await;

    loop {
        tokio::select! {
            biased;
            changed = target_rx.changed() => {
                if changed.is_err() {
                    let _ = stream.write_all(&DISCONNECT_PACKET).await;
                    let _ = stream.flush().await;
                    let _ = stream.shutdown().await;
                    return Ok(ResponderExit::Shutdown);
                }
                current_target = target_rx.borrow_and_update().clone();
                if current_target.is_none() {
                    let _ = stream.write_all(&DISCONNECT_PACKET).await;
                    let _ = stream.flush().await;
                    let _ = stream.shutdown().await;
                    return Ok(ResponderExit::TargetCleared);
                }
            }
            _ = ping_tick.tick() => {
                if awaiting_pingresp {
                    return Ok(ResponderExit::Disconnected);
                }
                if stream.write_all(&PINGREQ_PACKET).await.is_err() || stream.flush().await.is_err() {
                    return Ok(ResponderExit::Disconnected);
                }
                awaiting_pingresp = true;
            }
            pkt = mqtt5::read_packet(stream) => {
                let Ok((head, _body)) = pkt else {
                    return Ok(ResponderExit::Disconnected);
                };
                match head >> 4 {
                    PKT_PINGRESP => {
                        awaiting_pingresp = false;
                    }
                    PKT_DISCONNECT => {
                        return Ok(ResponderExit::Disconnected);
                    }
                    PKT_PUBLISH => {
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
                        let Ok(reply_pkt) = mqtt5::encode_publish_qos0_retained(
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
) -> Result<(), DiscoveryPublishError> {
    let client_id = generate_mqtt_client_id("dorat-pub-");
    let connect_pkt = mqtt5::encode_connect(&client_id, 30).map_err(|e| {
        DiscoveryPublishError::Permanent {
            message: e.to_string(),
        }
    })?;
    stream
        .write_all(&connect_pkt)
        .await
        .map_err(|e| DiscoveryPublishError::Transient {
            message: format!("MQTT CONNECT write failed: {e}"),
            retry_after_secs: None,
        })?;
    stream.flush().await.map_err(|e| DiscoveryPublishError::Transient {
        message: format!("MQTT CONNECT flush failed: {e}"),
        retry_after_secs: None,
    })?;

    let (connack_head, connack_body) =
        mqtt5::read_packet(stream).await.map_err(map_mqtt_read_err)?;
    mqtt5::decode_connack(connack_head, &connack_body).map_err(|message| {
        DiscoveryPublishError::Transient {
            message,
            retry_after_secs: None,
        }
    })?;

    let packet_id: u16 = 1;
    let publish_pkt = mqtt5::encode_publish_qos1_retained(topic, payload, packet_id, expiry_secs)
        .map_err(|e| DiscoveryPublishError::Permanent {
            message: e.to_string(),
        })?;
    stream
        .write_all(&publish_pkt)
        .await
        .map_err(|e| DiscoveryPublishError::Transient {
            message: format!("MQTT PUBLISH write failed: {e}"),
            retry_after_secs: None,
        })?;
    stream.flush().await.map_err(|e| DiscoveryPublishError::Transient {
        message: format!("MQTT PUBLISH flush failed: {e}"),
        retry_after_secs: None,
    })?;

    let (puback_head, puback_body) =
        mqtt5::read_packet(stream).await.map_err(map_mqtt_read_err)?;
    mqtt5::decode_puback(puback_head, &puback_body, packet_id).map_err(|message| {
        DiscoveryPublishError::Transient {
            message,
            retry_after_secs: None,
        }
    })?;

    let _ = stream.write_all(&DISCONNECT_PACKET).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn test_mqtt5_retained_publish_and_responder_streams() {
        use dorat_core::fixed_url::verify_announcement;

        let (mut client, mut broker) = tokio::io::duplex(4096);
        let broker_task = tokio::spawn(async move {
            let (h1, b1) = mqtt5::read_packet(&mut broker).await.unwrap();
            assert_eq!(h1, 0x10);
            assert_eq!(&b1[..8], &[0, 4, b'M', b'Q', b'T', b'T', 5, 0x02]);
            broker.write_all(&[0x20, 0x03, 0x00, 0x00, 0x00]).await.unwrap();

            let (h2, _) = mqtt5::read_packet(&mut broker).await.unwrap();
            assert_eq!(h2, 0x33);
            broker
                .write_all(&[0x40, 0x04, 0x00, 0x01, 0x10, 0x00])
                .await
                .unwrap();

            let (h3, b3) = mqtt5::read_packet(&mut broker).await.unwrap();
            assert_eq!(h3, 0xe0);
            assert!(b3.is_empty());
        });
        publish_mqtt5_retained_over_stream(&mut client, "dorat/fixed-url/t", br#"{"ok":true}"#, 7200)
            .await
            .unwrap();
        broker_task.await.unwrap();

        let id = FixedUrlIdentity::generate().unwrap();
        let expected_topic = id.mqtt_topic();
        let expected_req_topic = format!("{expected_topic}/req");
        let (target_tx, mut target_rx) = watch::channel(Some(AnnouncementTarget {
            public_url: "https://live-responder.tunl.online".to_string(),
            provider: "tunl.online".to_string(),
        }));
        let (mut rclient, mut rbroker) = tokio::io::duplex(8192);
        let id_clone = id.clone();
        let responder = tokio::spawn(async move {
            serve_mqtt5_responder_over_stream(
                &mut rclient,
                &id_clone,
                &mut target_rx,
                Duration::from_secs(5),
                Duration::from_secs(30),
            )
            .await
        });

        let (h1, _) = mqtt5::read_packet(&mut rbroker).await.unwrap();
        assert_eq!(h1, 0x10);
        rbroker.write_all(&[0x20, 0x03, 0x00, 0x00, 0x00]).await.unwrap();

        let (h2, b2) = mqtt5::read_packet(&mut rbroker).await.unwrap();
        assert_eq!(h2, 0x82);
        let tlen = u16::from_be_bytes([b2[3], b2[4]]) as usize;
        assert_eq!(std::str::from_utf8(&b2[5..5 + tlen]).unwrap(), expected_req_topic);
        rbroker.write_all(&[0x90, 0x04, 0x00, 0x01, 0x00, 0x00]).await.unwrap();

        let probe = mqtt5::encode_publish_qos0_retained(&expected_req_topic, b"?", 60).unwrap();
        rbroker.write_all(&probe).await.unwrap();

        let (h3, b3) = mqtt5::read_packet(&mut rbroker).await.unwrap();
        assert_eq!(h3, 0x31);
        let rtlen = u16::from_be_bytes([b3[0], b3[1]]) as usize;
        assert_eq!(std::str::from_utf8(&b3[2..2 + rtlen]).unwrap(), expected_topic);
        let (props_len, next) = mqtt5::decode_varint(&b3, 2 + rtlen).unwrap();
        let payload_str = std::str::from_utf8(&b3[next + props_len..]).unwrap();
        let ann: SignedTunnelAnnouncement = serde_json::from_str(payload_str).unwrap();
        assert_eq!(
            verify_announcement(&ann, &id.topic_id, &id.ed25519_public_key_b64, unix_now_secs())
                .unwrap(),
            "https://live-responder.tunl.online:443"
        );

        let _ = target_tx.send(None);
        let (h4, _) = mqtt5::read_packet(&mut rbroker).await.unwrap();
        assert_eq!(h4, 0xe0);
        assert_eq!(responder.await.unwrap().unwrap(), ResponderExit::TargetCleared);
    }

    #[test]
    fn test_parse_urls_and_retry_after() {
        let t = parse_https_publish_url("https://ntfy.example:8443/topic").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.path.as_str()), ("ntfy.example", 8443, "/topic"));
        assert!(parse_https_publish_url("http://ntfy.sh/dorat-abc123").is_err());
        assert!(parse_https_publish_url("https://user:pass@ntfy.sh/topic").is_err());
        assert!(parse_https_publish_url("https://ntfy.sh/topic?poll=1").is_err());

        assert_eq!(
            parse_mqtt_broker_addr("mqtts://broker.emqx.io:8883").unwrap(),
            ("broker.emqx.io".to_string(), 8883)
        );
        assert_eq!(
            parse_mqtt_broker_addr("[::1]:8884").unwrap(),
            ("::1".to_string(), 8884)
        );
        assert!(parse_mqtt_broker_addr("broker.emqx.io:0").is_err());
        assert!(parse_mqtt_broker_addr("user:pass@broker.emqx.io:8883").is_err());

        let mut h = HeaderMap::new();
        assert_eq!(parse_retry_after_secs(&h), None);
        h.insert(header::RETRY_AFTER, "12".parse().unwrap());
        assert_eq!(parse_retry_after_secs(&h), Some(12));
        h.insert(header::RETRY_AFTER, "0".parse().unwrap());
        assert_eq!(parse_retry_after_secs(&h), None);
    }

    #[tokio::test]
    async fn test_ntfy_http_stub_classifies_statuses_and_retry_after() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let responses = [
                ("200 OK", "", "ok"),
                ("429 Too Many Requests", "Retry-After: 45\r\n", "slow down"),
                ("503 Service Unavailable", "", "busy"),
                ("400 Bad Request", "", "bad topic"),
                ("302 Found", "", "redirect"),
            ];
            for (status, extra_hdr, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = vec![0u8; 4096];
                let n = sock.read(&mut req_buf).await.unwrap();
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                assert!(req_str.starts_with("POST /dorat-test HTTP/1.1\r\n"));
                assert!(req_str.to_ascii_lowercase().contains("content-type: text/plain; charset=utf-8\r\n"));
                assert!(req_str.ends_with(r#"{"signed":true}"#));
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let cases = [
            Ok(()),
            Err(DiscoveryPublishError::Transient {
                message: "HTTP 429: slow down".to_string(),
                retry_after_secs: Some(45),
            }),
            Err(DiscoveryPublishError::Transient {
                message: "HTTP 503: busy".to_string(),
                retry_after_secs: None,
            }),
            Err(DiscoveryPublishError::Permanent {
                message: "HTTP 400: bad topic".to_string(),
            }),
            Err(DiscoveryPublishError::Permanent {
                message: "HTTP 302: redirect".to_string(),
            }),
        ];
        for expected in cases {
            let stream = TcpStream::connect(addr).await.unwrap();
            let got = publish_ntfy_over_stream(
                stream,
                "/dorat-test",
                "ntfy2.com",
                r#"{"signed":true}"#.to_string(),
            )
            .await;
            assert_eq!(got, expected);
        }
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn test_handle_cadence_backoff_parking_and_responder_lifecycle() {
        let id = FixedUrlIdentity::generate().unwrap();
        let primary = MockAnnouncementChannel::new();
        let backup = MockAnnouncementChannel::with_responder();
        let logs = Arc::new(Mutex::new(Vec::<TunnelLogEntry>::new()));
        let logs_cb = Arc::clone(&logs);
        let on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync> = Arc::new(move |e| {
            logs_cb.lock().unwrap().push(e);
        });

        let mut handle = EndpointAnnouncementHandle::spawn(
            id.clone(),
            AnnouncementChannels {
                primary: Arc::clone(&primary) as Arc<dyn AnnouncementChannel>,
                backup: Some(Arc::clone(&backup) as Arc<dyn AnnouncementChannel>),
            },
            AnnouncementConfig::default(),
            on_log,
        );
        tokio::task::yield_now().await;
        assert_eq!(backup.responder_starts(), 1);
        assert_eq!(backup.responder_active(), 1);

        // Dual success -> logs exact v0.1.12 message, no retry until 3600s refresh.
        handle.update_target(Some(AnnouncementTarget {
            public_url: "https://one.tunl.online".to_string(),
            provider: "tunl.online".to_string(),
        }));
        tokio::task::yield_now().await;
        assert_eq!(primary.records().len(), 1);
        assert_eq!(backup.records().len(), 1);
        assert!(logs.lock().unwrap().iter().any(|l| {
            l.level == TunnelLogLevel::Info
                && l.message == "Synced fixed URL address (tunl.online, ntfy + EMQX MQTT)"
        }));

        // Refresh fires at 3600s.
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        assert_eq!(primary.records().len(), 2);

        // Primary fails, backup succeeds -> success without backoff.
        primary.queue_failure(DiscoveryPublishError::Transient {
            message: "ntfy down".to_string(),
            retry_after_secs: None,
        });
        handle.update_target(Some(AnnouncementTarget {
            public_url: "https://two.trycloudflare.com".to_string(),
            provider: "cloudflare".to_string(),
        }));
        tokio::task::yield_now().await;
        assert_eq!(backup.records().len(), 3);
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(backup.records().len(), 3, "no retry when backup succeeded");

        // All fail transiently -> 2s, 5s, 15s, 60s, then Retry-After capped at 3600s (primary first).
        for _ in 0..5 {
            primary.queue_failure(DiscoveryPublishError::Transient {
                message: "p".to_string(),
                retry_after_secs: None,
            });
            backup.queue_failure(DiscoveryPublishError::Transient {
                message: "b".to_string(),
                retry_after_secs: None,
            });
        }
        primary.queue_failure(DiscoveryPublishError::Transient {
            message: "p-ra".to_string(),
            retry_after_secs: Some(9999),
        });
        backup.queue_failure(DiscoveryPublishError::Transient {
            message: "b-ra".to_string(),
            retry_after_secs: Some(12),
        });
        handle.update_target(Some(AnnouncementTarget {
            public_url: "https://three.tunnl.gg".to_string(),
            provider: "tunnl.gg".to_string(),
        }));
        tokio::task::yield_now().await;
        let mut expected_count = primary.records().len();
        for expected_wait in [2, 5, 15, 60, 60, 3600] {
            tokio::time::advance(Duration::from_secs(expected_wait - 1)).await;
            tokio::task::yield_now().await;
            assert_eq!(
                primary.records().len(),
                expected_count,
                "fired early before {expected_wait}s wait"
            );
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            expected_count += 1;
            assert_eq!(
                primary.records().len(),
                expected_count,
                "did not fire at {expected_wait}s wait"
            );
        }

        // All permanent -> parks indefinitely until target changes.
        primary.queue_failure(DiscoveryPublishError::Permanent {
            message: "bad url".to_string(),
        });
        backup.queue_failure(DiscoveryPublishError::Permanent {
            message: "bad broker".to_string(),
        });
        handle.update_target(Some(AnnouncementTarget {
            public_url: "https://four.lhr.life".to_string(),
            provider: "localhost.run".to_string(),
        }));
        tokio::task::yield_now().await;
        let parked_count = primary.records().len();
        tokio::time::advance(Duration::from_secs(7200)).await;
        tokio::task::yield_now().await;
        assert_eq!(primary.records().len(), parked_count);
        assert!(logs.lock().unwrap().iter().any(|l| {
            l.level == TunnelLogLevel::Error
                && l.message == "Fixed URL sync error: bad url; EMQX MQTT backup: bad broker"
        }));

        // Target change wakes from park and resets attempt counter.
        handle.update_target(Some(AnnouncementTarget {
            public_url: "https://five.tunl.online".to_string(),
            provider: "tunl.online".to_string(),
        }));
        tokio::task::yield_now().await;
        assert_eq!(primary.records().len(), parked_count + 1);

        // Stop aborts the backup responder task.
        handle.stop();
        tokio::task::yield_now().await;
        assert_eq!(backup.responder_active(), 0);
    }
}
