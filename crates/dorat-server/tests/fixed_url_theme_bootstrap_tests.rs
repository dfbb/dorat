use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dorat_core::fixed_url::{
    DEFAULT_MQTT_BROKER_TLS_ADDR, LIVECODES_GH_PAGES_SANDBOX_ORIGIN, LIVECODES_SANDBOX_ORIGIN,
    SIGNED_RECORD_TTL_SECS, SignedTunnelAnnouncement, verify_announcement,
};
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, RemoteTunnelState, ServerControl, TunnelLogLevel,
    TunnelProvider, WireFrame, decode_wire_packet, try_encode_frame,
};
use dorat_core::remote_store::load_fixed_url_identity;
use dorat_server::{
    MqttPublisher, NtfyPublishError, NtfyPublisher, NtfySyncConfig, ServerManager, ServerOpts,
    ServerTunnelOrigin, is_allowed_bootstrap_origin, spawn_remote_http,
};
use dorat_tunnel::{
    TunnelEvent, TunnelHttpRequest, TunnelOrigin, TunnelWsDecision, TunnelWsRequest,
};
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_tungstenite::client_async;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const VALID_PASSWORD: &str = "correct-horse-battery-staple-42";

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let mut rnd = [0u8; 4];
        let _ = getrandom::fill(&mut rnd);
        let path = std::env::temp_dir().join(format!(
            "dorat-fixed-url-tests-{label}-{}-{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            rnd[0],
            rnd[1],
            rnd[2],
            rnd[3]
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn write_config(&self, toml: &str) {
        std::fs::write(self.path.join("config.toml"), toml).expect("write config.toml");
    }

    fn write_theme(&self, name: &str, contents: &str) {
        let dir = self.path.join("themes");
        std::fs::create_dir_all(&dir).expect("create themes dir");
        std::fs::write(dir.join(name), contents).expect("write theme file");
    }

    fn opts(&self, enable_remote_http: bool) -> ServerOpts {
        ServerOpts {
            config_path: self.path.join("config.toml"),
            state_dir: self.path.join("state"),
            history_dir: self.path.join("history"),
            attachment_dir: Some(self.path.join("paste")),
            install_signal_handlers: false,
            watch_config: false,
            enable_remote_http,
            enable_cloudflare_tunnel: false,
            ..ServerOpts::default()
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone)]
struct PublishedRecord {
    url: String,
    body: String,
    at: Instant,
}

struct MockNtfyPublisher {
    records: Mutex<Vec<PublishedRecord>>,
    failures: Mutex<std::collections::VecDeque<NtfyPublishError>>,
}

impl MockNtfyPublisher {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            records: Mutex::new(Vec::new()),
            failures: Mutex::new(std::collections::VecDeque::new()),
        })
    }

    fn queue_failure(&self, err: NtfyPublishError) {
        self.failures.lock().unwrap().push_back(err);
    }

    fn records(&self) -> Vec<PublishedRecord> {
        self.records.lock().unwrap().clone()
    }
}

impl NtfyPublisher for MockNtfyPublisher {
    fn publish(
        &self,
        publish_url: String,
        body: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), NtfyPublishError>> + Send>> {
        self.records.lock().unwrap().push(PublishedRecord {
            url: publish_url,
            body,
            at: Instant::now(),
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
}

#[derive(Debug, Clone)]
struct PublishedMqttRecord {
    broker_addr: String,
    topic: String,
    payload: String,
    expiry_secs: u32,
}

struct MockMqttPublisher {
    records: Mutex<Vec<PublishedMqttRecord>>,
    failures: Mutex<std::collections::VecDeque<NtfyPublishError>>,
}

impl MockMqttPublisher {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            records: Mutex::new(Vec::new()),
            failures: Mutex::new(std::collections::VecDeque::new()),
        })
    }

    fn queue_failure(&self, err: NtfyPublishError) {
        self.failures.lock().unwrap().push_back(err);
    }

    fn records(&self) -> Vec<PublishedMqttRecord> {
        self.records.lock().unwrap().clone()
    }
}

impl MqttPublisher for MockMqttPublisher {
    fn publish_retained(
        &self,
        broker_addr: String,
        topic: String,
        payload: String,
        expiry_secs: u32,
    ) -> Pin<Box<dyn Future<Output = Result<(), NtfyPublishError>> + Send>> {
        self.records.lock().unwrap().push(PublishedMqttRecord {
            broker_addr,
            topic,
            payload,
            expiry_secs,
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
}

async fn wait_for_mqtt_records(
    mock: &MockMqttPublisher,
    min_count: usize,
) -> Vec<PublishedMqttRecord> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let recs = mock.records();
        if recs.len() >= min_count {
            return recs;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {min_count} MQTT publishes (got {})",
            recs.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

async fn wait_for_records(mock: &MockNtfyPublisher, min_count: usize) -> Vec<PublishedRecord> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let recs = mock.records();
        if recs.len() >= min_count {
            return recs;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {min_count} ntfy publishes (got {})",
            recs.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn send_http(
    addr: std::net::SocketAddr,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, HeaderMap, Bytes) {
    let tcp = TcpStream::connect(addr).await.expect("connect TCP");
    let (mut sender, conn) = http1::handshake(TokioIo::new(tcp))
        .await
        .expect("HTTP handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, addr.to_string());
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = req
        .body(Full::new(Bytes::from(body.to_owned())))
        .expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let resp_body = resp.into_body().collect().await.expect("collect").to_bytes();
    (status, resp_headers, resp_body)
}

fn build_ws_request(
    url: &str,
    headers: &[(&str, &str)],
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let mut req = url.into_client_request().expect("build ws request");
    for (k, v) in headers {
        let name: http::HeaderName = k.parse().expect("header name");
        let val = HeaderValue::from_str(v).expect("header value");
        req.headers_mut().append(name, val);
    }
    req
}

fn make_hello_frame(client_kind: ClientKind) -> WireFrame {
    WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        supports_snapshot: false,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    })
    .unwrap()
}

fn extract_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header")
        .to_str()
        .unwrap();
    raw.split(';').next().unwrap().trim().to_string()
}

#[tokio::test]
async fn test_ntfy_sync_connect_provider_switch_and_refresh() {
    let dir = TestDir::new("ntfy-switch");
    dir.write_config(&format!(
        "[remote]\nenabled = true\nport = 0\npassword = \"{VALID_PASSWORD}\"\n"
    ));

    let mgr = ServerManager::new(dir.opts(false)).expect("ServerManager::new");
    let mock = MockNtfyPublisher::new();
    mgr.set_ntfy_publisher(Arc::clone(&mock) as Arc<dyn NtfyPublisher>);
    mgr.set_mqtt_publisher(None);
    mgr.set_ntfy_sync_config(NtfySyncConfig {
        ntfy_base_url: "https://ntfy2.com".to_string(),
        mqtt_broker_addr: None,
        refresh_interval: Duration::from_millis(120),
        retry_backoff: vec![Duration::from_millis(20), Duration::from_millis(40)],
    });

    // Enabling remote access loads/creates persistent FixedUrlIdentity in state_dir.
    mgr.reload_config().await;
    let id1 = mgr
        .fixed_url_identity()
        .expect("identity created on remote enable");
    let disk_id = load_fixed_url_identity(&dir.path.join("state"))
        .expect("load persisted identity")
        .expect("identity exists on disk");
    assert_eq!(id1.topic_id, disk_id.topic_id);
    assert_eq!(id1.ed25519_public_key_b64, disk_id.ed25519_public_key_b64);

    // Reloading preserves the exact same permanent identity.
    mgr.reload_config().await;
    assert_eq!(
        mgr.fixed_url_identity().unwrap().topic_id,
        disk_id.topic_id
    );

    // Connect and switch across all 4 tunnel providers.
    let switches = [
        (TunnelProvider::Cloudflare, "https://cf-one.trycloudflare.com"),
        (TunnelProvider::TunnlGg, "https://abc.tunnl.gg"),
        (TunnelProvider::TunlOnline, "https://xyz.tunl.online"),
        (TunnelProvider::LocalhostRun, "https://demo.lhr.life"),
    ];

    for (idx, (provider, public_url)) in switches.iter().enumerate() {
        mgr.apply_tunnel_event(TunnelEvent::StateChanged(RemoteTunnelState::Connected {
            provider: Some(*provider),
            public_url: (*public_url).to_string(),
            edge_colo: None,
            rtt_ms: None,
        }));
        let recs = wait_for_records(&mock, idx + 1).await;
        let rec = recs
            .iter()
            .rev()
            .find(|r| {
                serde_json::from_str::<SignedTunnelAnnouncement>(&r.body)
                    .is_ok_and(|a| a.provider == provider.display_name())
            })
            .expect("record for provider switch");
        assert_eq!(rec.url, format!("https://ntfy2.com/{}", id1.topic_id));
        let ann: SignedTunnelAnnouncement =
            serde_json::from_str(&rec.body).expect("parse announcement");
        let verified_url = verify_announcement(
            &ann,
            &id1.topic_id,
            &id1.ed25519_public_key_b64,
            unix_now_secs(),
        )
        .expect("verify Ed25519 signature");
        assert_eq!(verified_url, format!("{public_url}:443"));
        assert_eq!(ann.provider, provider.display_name());
    }

    // Refresh interval triggers additional publish while staying connected.
    let before_refresh = mock.records().len();
    let after_refresh = wait_for_records(&mock, before_refresh + 1).await;
    let last_ann: SignedTunnelAnnouncement =
        serde_json::from_str(&after_refresh.last().unwrap().body).unwrap();
    assert_eq!(last_ann.provider, "localhost.run");

    // Disabling remote stops syncing cleanly.
    dir.write_config("[remote]\nenabled = false\nport = 0\n");
    mgr.reload_config().await;
    let count_after_disable = mock.records().len();
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(mock.records().len(), count_after_disable);

    mgr.shutdown_async().await;
}

#[tokio::test]
async fn test_ntfy_sync_retry_backoff_and_retry_after() {
    let dir = TestDir::new("ntfy-retry");
    dir.write_config(&format!(
        "[remote]\nenabled = true\nport = 0\npassword = \"{VALID_PASSWORD}\"\n"
    ));

    let mgr = ServerManager::new(dir.opts(false)).expect("ServerManager::new");
    let mock = MockNtfyPublisher::new();
    mock.queue_failure(NtfyPublishError::Transient {
        message: "HTTP 503".to_string(),
        retry_after_secs: None,
    });
    mock.queue_failure(NtfyPublishError::Transient {
        message: "HTTP 429".to_string(),
        retry_after_secs: Some(1),
    });
    mgr.set_ntfy_publisher(Arc::clone(&mock) as Arc<dyn NtfyPublisher>);
    mgr.set_mqtt_publisher(None);
    mgr.set_ntfy_sync_config(NtfySyncConfig {
        ntfy_base_url: "https://ntfy2.com".to_string(),
        mqtt_broker_addr: None,
        refresh_interval: Duration::from_secs(3600),
        retry_backoff: vec![Duration::from_millis(40), Duration::from_millis(80)],
    });
    mgr.reload_config().await;
    let id = mgr.fixed_url_identity().unwrap();

    mgr.apply_tunnel_event(TunnelEvent::StateChanged(RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::Cloudflare),
        public_url: "https://retry.trycloudflare.com".to_string(),
        edge_colo: None,
        rtt_ms: None,
    }));

    // 1st attempt fails 503 -> waits ~40ms backoff -> 2nd attempt fails 429 (Retry-After: 1) -> waits ~1s -> 3rd succeeds.
    let recs = wait_for_records(&mock, 3).await;
    assert_eq!(recs.len(), 3);
    let backoff_gap = recs[1].at.duration_since(recs[0].at);
    assert!(
        backoff_gap >= Duration::from_millis(30),
        "expected backoff gap >= 30ms, got {backoff_gap:?}"
    );
    let retry_after_gap = recs[2].at.duration_since(recs[1].at);
    assert!(
        retry_after_gap >= Duration::from_millis(900),
        "expected Retry-After gap >= 900ms, got {retry_after_gap:?}"
    );

    // Verify tunnel logs recorded failure + success without ever leaking the private seed.
    let (_, logs) = mgr.remote_tunnel_snapshot();
    assert!(logs.iter().any(|l| l.level == TunnelLogLevel::Warn && l.message.contains("retrying")));
    assert!(logs.iter().any(|l| l.level == TunnelLogLevel::Info && l.message.contains("Synced fixed URL")));
    let seed = id.ed25519_seed_b64;
    for l in &logs {
        assert!(!l.message.contains(&seed), "private seed must never appear in logs");
    }

    mgr.shutdown_async().await;
}

#[tokio::test]
async fn test_ntfy_sync_emqx_mqtt_backup_fallback_and_dual_publish() {
    let dir = TestDir::new("ntfy-emqx-backup");
    dir.write_config(&format!(
        "[remote]\nenabled = true\nport = 0\npassword = \"{VALID_PASSWORD}\"\n"
    ));

    let mgr = ServerManager::new(dir.opts(false)).expect("ServerManager::new");
    let mock_ntfy = MockNtfyPublisher::new();
    let mock_mqtt = MockMqttPublisher::new();
    mgr.set_ntfy_publisher(Arc::clone(&mock_ntfy) as Arc<dyn NtfyPublisher>);
    mgr.set_mqtt_publisher(Some(Arc::clone(&mock_mqtt) as Arc<dyn MqttPublisher>));
    mgr.set_ntfy_sync_config(NtfySyncConfig {
        ntfy_base_url: "https://ntfy2.com".to_string(),
        mqtt_broker_addr: Some(DEFAULT_MQTT_BROKER_TLS_ADDR.to_string()),
        refresh_interval: Duration::from_secs(3600),
        retry_backoff: vec![Duration::from_millis(30), Duration::from_millis(60)],
    });
    mgr.reload_config().await;
    let id = mgr.fixed_url_identity().expect("identity initialized");

    // 1. Both ntfy2.com and EMQX MQTT succeed -> dual publish with identical signed payload.
    mgr.apply_tunnel_event(TunnelEvent::StateChanged(RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::TunlOnline),
        public_url: "https://dual.tunl.online".to_string(),
        edge_colo: None,
        rtt_ms: None,
    }));
    let ntfy_recs = wait_for_records(&mock_ntfy, 1).await;
    let mqtt_recs = wait_for_mqtt_records(&mock_mqtt, 1).await;
    assert_eq!(mqtt_recs[0].broker_addr, "broker.emqx.io:8883");
    assert_eq!(mqtt_recs[0].topic, id.mqtt_topic());
    assert_eq!(mqtt_recs[0].expiry_secs, SIGNED_RECORD_TTL_SECS as u32);
    assert_eq!(mqtt_recs[0].payload, ntfy_recs[0].body);
    let ann: SignedTunnelAnnouncement = serde_json::from_str(&mqtt_recs[0].payload).unwrap();
    assert_eq!(
        verify_announcement(&ann, &id.topic_id, &id.ed25519_public_key_b64, unix_now_secs())
            .unwrap(),
        "https://dual.tunl.online:443"
    );

    // 2. Primary ntfy2.com fails (e.g. TLS/DNS unreachable), EMQX MQTT backup succeeds -> fallback succeeds without retry spam.
    mock_ntfy.queue_failure(NtfyPublishError::Transient {
        message: "ntfy TLS handshake failed: blocked".to_string(),
        retry_after_secs: None,
    });
    mgr.apply_tunnel_event(TunnelEvent::StateChanged(RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::Cloudflare),
        public_url: "https://backup-only.trycloudflare.com".to_string(),
        edge_colo: None,
        rtt_ms: None,
    }));
    let mqtt_recs2 = wait_for_mqtt_records(&mock_mqtt, 2).await;
    let ann2: SignedTunnelAnnouncement = serde_json::from_str(&mqtt_recs2[1].payload).unwrap();
    assert_eq!(
        verify_announcement(&ann2, &id.topic_id, &id.ed25519_public_key_b64, unix_now_secs())
            .unwrap(),
        "https://backup-only.trycloudflare.com:443"
    );
    // Ensure no tight retry loop fired when EMQX backup already succeeded.
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert_eq!(mock_mqtt.records().len(), 2);
    let (_, logs) = mgr.remote_tunnel_snapshot();
    assert!(logs.iter().any(|l| {
        l.level == TunnelLogLevel::Warn && l.message.contains("using EMQX MQTT backup")
    }));
    assert!(logs.iter().any(|l| {
        l.level == TunnelLogLevel::Info && l.message.contains("via EMQX MQTT")
    }));

    // 3. Both ntfy2.com and EMQX MQTT fail transiently -> retries after backoff and recovers via EMQX.
    mock_ntfy.queue_failure(NtfyPublishError::Transient {
        message: "ntfy down".to_string(),
        retry_after_secs: None,
    });
    mock_mqtt.queue_failure(NtfyPublishError::Transient {
        message: "emqx transient timeout".to_string(),
        retry_after_secs: None,
    });
    mock_ntfy.queue_failure(NtfyPublishError::Transient {
        message: "ntfy still down".to_string(),
        retry_after_secs: None,
    });
    mgr.apply_tunnel_event(TunnelEvent::StateChanged(RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::LocalhostRun),
        public_url: "https://recovered.lhr.life".to_string(),
        edge_colo: None,
        rtt_ms: None,
    }));
    let mqtt_recs3 = wait_for_mqtt_records(&mock_mqtt, 4).await;
    let ann3: SignedTunnelAnnouncement = serde_json::from_str(&mqtt_recs3[3].payload).unwrap();
    assert_eq!(
        verify_announcement(&ann3, &id.topic_id, &id.ed25519_public_key_b64, unix_now_secs())
            .unwrap(),
        "https://recovered.lhr.life:443"
    );

    mgr.shutdown_async().await;
}

#[tokio::test]
#[ignore = "requires live internet access to broker.emqx.io"]
async fn test_live_emqx_mqtt5_e2e_publish_and_browser_fallback() {
    use dorat_core::fixed_url::{FixedUrlIdentity, build_fixed_bootstrap_html};
    use dorat_server::{Mqtt5TlsPublisher, NtfySyncTarget};
    use std::process::{Command, Stdio};

    let id = FixedUrlIdentity::generate().expect("generate ephemeral identity");
    let publisher = Mqtt5TlsPublisher::default();

    // 1. Start the real persistent MQTTS responder on broker.emqx.io:8883 (using webpki-roots).
    let (target_tx, target_rx) = watch::channel(Some(NtfySyncTarget {
        public_url: "https://emqx-live-smoke.tunl.online".to_string(),
        provider: "tunl.online".to_string(),
    }));
    let on_log: Arc<dyn Fn(dorat_core::protocol::TunnelLogEntry) + Send + Sync> =
        Arc::new(|_| {});
    let responder_fut = publisher
        .run_responder(
            DEFAULT_MQTT_BROKER_TLS_ADDR.to_string(),
            id.clone(),
            target_rx,
            on_log,
        )
        .expect("Mqtt5TlsPublisher provides live responder");
    let responder_handle = tokio::spawn(responder_fut);

    // Also verify retained MQTTS publish to broker.emqx.io:8883 succeeds cleanly.
    let ann = id
        .sign_announcement(
            "https://emqx-live-smoke.tunl.online",
            "tunl.online",
            unix_now_secs(),
        )
        .expect("sign announcement");
    publisher
        .publish_retained(
            DEFAULT_MQTT_BROKER_TLS_ADDR.to_string(),
            id.mqtt_topic(),
            serde_json::to_string(&ann).unwrap(),
            60,
        )
        .await
        .expect("live MQTTS publish to broker.emqx.io:8883");

    // Allow responder to complete TLS handshake + SUBSCRIBE .../req on broker.emqx.io:8883.
    tokio::time::sleep(Duration::from_millis(1200)).await;

    // 2. Run actual generated bootstrap JS in Node.js with ntfy2.com simulated unreachable,
    //    using Node's real WebSocket to connect to wss://broker.emqx.io:8084/mqtt!
    let html = build_fixed_bootstrap_html(
        &id.topic_id,
        &id.ed25519_public_key_b64,
        "https://ntfy2.com",
    );
    let script_start = html.find("<script>").expect("script tag") + "<script>".len();
    let script_end = html.rfind("</script>").expect("closing script tag");
    let bootstrap_js = &html[script_start..script_end];

    let runner = r##"
const fs = require('node:fs');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const js = fs.readFileSync(0, 'utf8');
const els = {
  "dorat-boot-root": { style: { setProperty() {} } },
  "dorat-boot-status": { textContent: "", hidden: false },
  "dorat-boot-form": { hidden: true, addEventListener() {} },
  "dorat-boot-pw": { value: "", focus() {} },
  "dorat-boot-submit": { disabled: false },
  "dorat-boot-retry": { hidden: true, addEventListener() {} },
  "dorat-boot-error": { textContent: "", hidden: true },
  "dorat-boot-meta": { textContent: "", hidden: true },
};
const doc = {
  head: { firstChild: null, insertBefore() {}, appendChild() {}, querySelector() { return null; } },
  documentElement: { attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; }, style: { setProperty() {} } },
  getElementById(id) { return els[id] || null; },
  querySelector() { return null; },
  createElement(tag) { return { tag, attrs: {}, setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k]; } }; },
};
const sandbox = {
  document: doc, window: {}, crypto: globalThis.crypto, WebSocket: globalThis.WebSocket,
  fetch: async (url) => {
    if (url.includes("ntfy2.com")) throw new TypeError("Failed to fetch (simulated ntfy2.com blocked)");
    if (url === "https://emqx-live-smoke.tunl.online/_remote/status") return { ok: true, status: 200, json: async () => ({ ok: true }) };
    throw new Error("unexpected fetch: " + url);
  },
  AbortController, URL, TextEncoder, TextDecoder, ArrayBuffer, Uint8Array, BigInt,
  atob, JSON, Math, Number, Array, Object, Promise, Error, RegExp, Date,
  setTimeout, clearTimeout, encodeURIComponent,
};
vm.runInNewContext(js, sandbox);
(async () => {
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    if (sandbox.window.__DORAT_BOOTSTRAP__ && sandbox.window.__DORAT_BOOTSTRAP__.apiBase) break;
    await new Promise((r) => setTimeout(r, 100));
  }
  assert.equal(sandbox.window.__DORAT_BOOTSTRAP__.apiBase, "https://emqx-live-smoke.tunl.online", "err=" + els["dorat-boot-error"].textContent);
  console.log("LIVE_EMQX_OK", sandbox.window.__DORAT_BOOTSTRAP__.apiBase);
  process.exit(0);
})().catch((e) => { console.error(e); process.exit(1); });
"##;

    let bootstrap_js_owned = bootstrap_js.to_string();
    let out = tokio::task::spawn_blocking(move || {
        let mut child = Command::new("node")
            .arg("-e")
            .arg(runner)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn node");
        {
            use std::io::Write as _;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(bootstrap_js_owned.as_bytes())
                .unwrap();
        }
        child.wait_with_output().expect("wait node")
    })
    .await
    .expect("spawn_blocking node");

    // 3. Stop responder and clean up retained slot on EMQX.
    let _ = target_tx.send(None);
    responder_handle.abort();
    let _ = publisher
        .publish_retained(
            DEFAULT_MQTT_BROKER_TLS_ADDR.to_string(),
            id.mqtt_topic(),
            String::new(),
            1,
        )
        .await;

    assert!(
        out.status.success(),
        "live EMQX bootstrap fallback failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn test_status_theme_payload_and_live_theme_changed_broadcast() {
    let dir = TestDir::new("theme-sync");
    dir.write_theme(
        "dorat-test-dark",
        "background = #1e1e2e\nforeground = #cdd6f4\ncursor-color = #f5e0dc\n",
    );
    dir.write_theme(
        "dorat-test-light",
        "background = #eff1f5\nforeground = #4c4f69\ncursor-color = #dc8a78\n",
    );
    dir.write_config(&format!(
        "theme = \"dorat-test-dark\"\n\n[remote]\nenabled = true\nport = 0\npassword = \"{VALID_PASSWORD}\"\n"
    ));

    let mgr = ServerManager::new(dir.opts(true)).expect("ServerManager::new");
    let mut remote_cfg = mgr.config().remote;
    remote_cfg.port = 0;
    let handle = spawn_remote_http(&remote_cfg, Arc::clone(&mgr))
        .await
        .expect("spawn_remote_http");
    let addr = handle.bound_addr();

    // Unauthenticated GET /_remote/status returns the dark theme payload.
    let (st, _, body) = send_http(addr, Method::GET, "/_remote/status", &[], "").await;
    assert_eq!(st, StatusCode::OK);
    let status_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status_json["authenticated"], false);
    assert_eq!(status_json["theme"]["is_dark"], true);
    assert_eq!(status_json["theme"]["background"], "#1e1e2e");
    assert_eq!(status_json["theme"]["foreground"], "#cdd6f4");

    // WebSocket Welcome carries the same theme payload.
    let ws_url = format!("ws://{addr}/ws");
    let ws_req = build_ws_request(&ws_url, &[("X-Remote-Password", VALID_PASSWORD)]);
    let (mut ws, _) = connect_async(ws_req).await.expect("connect WS");
    ws.send(Message::Binary(
        try_encode_frame(&make_hello_frame(ClientKind::Web)).unwrap(),
    ))
    .await
    .unwrap();

    let mut saw_welcome_theme = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let msg = tokio::time::timeout(Duration::from_secs(1), ws.next())
            .await
            .expect("WS recv")
            .expect("WS item")
            .expect("WS ok");
        if let Message::Binary(bin) = msg {
            for frame in decode_wire_packet(&bin).unwrap() {
                if let WireFrame::ControlJson(raw) = frame
                    && let Ok(ServerControl::Welcome { theme: Some(t), .. }) =
                        serde_json::from_str::<ServerControl>(&raw)
                {
                    assert!(t.is_dark);
                    assert_eq!(t.background, "#1e1e2e");
                    saw_welcome_theme = true;
                }
            }
        }
        if saw_welcome_theme {
            break;
        }
    }
    assert!(saw_welcome_theme, "Welcome must include active theme");

    // Updating config.toml to light theme broadcasts ThemeChanged and updates /_remote/status.
    dir.write_config(&format!(
        "theme = \"dorat-test-light\"\n\n[remote]\nenabled = true\nport = 0\npassword = \"{VALID_PASSWORD}\"\n"
    ));
    mgr.reload_config().await;

    let mut saw_theme_changed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let msg = tokio::time::timeout(Duration::from_secs(1), ws.next())
            .await
            .expect("WS recv")
            .expect("WS item")
            .expect("WS ok");
        if let Message::Binary(bin) = msg {
            for frame in decode_wire_packet(&bin).unwrap() {
                if let WireFrame::ControlJson(raw) = frame
                    && let Ok(ServerControl::ThemeChanged { theme }) =
                        serde_json::from_str::<ServerControl>(&raw)
                {
                    assert!(!theme.is_dark);
                    assert_eq!(theme.background, "#eff1f5");
                    assert_eq!(theme.foreground, "#4c4f69");
                    saw_theme_changed = true;
                }
            }
        }
        if saw_theme_changed {
            break;
        }
    }
    assert!(saw_theme_changed, "clients must receive ThemeChanged on config reload");

    let (st2, _, body2) = send_http(addr, Method::GET, "/_remote/status", &[], "").await;
    assert_eq!(st2, StatusCode::OK);
    let status2: serde_json::Value = serde_json::from_slice(&body2).unwrap();
    assert_eq!(status2["theme"]["is_dark"], false);
    assert_eq!(status2["theme"]["background"], "#eff1f5");

    handle.shutdown();
    mgr.shutdown_async().await;
}

#[test]
fn test_is_allowed_bootstrap_origin_validation() {
    assert!(is_allowed_bootstrap_origin(Some(LIVECODES_SANDBOX_ORIGIN)));
    assert!(is_allowed_bootstrap_origin(Some(LIVECODES_GH_PAGES_SANDBOX_ORIGIN)));
    assert!(is_allowed_bootstrap_origin(Some("https://livecodes.io")));
    assert!(is_allowed_bootstrap_origin(Some(
        "https://abc123.livecodes-sandbox.pages.dev"
    )));
    assert!(is_allowed_bootstrap_origin(Some(
        "https://preview-v9.livecodes-sandbox.pages.dev:443"
    )));

    for bad in [
        None,
        Some(""),
        Some("null"),
        Some("http://livecodes-sandbox.pages.dev"),
        Some("https://livecodes-sandbox.pages.dev:8443"),
        Some("https://livecodes-sandbox.pages.dev:0"),
        Some("https://user:pass@livecodes-sandbox.pages.dev"),
        Some("https://livecodes-sandbox.pages.dev/v9"),
        Some("https://evil-livecodes-sandbox.pages.dev"),
        Some("https://livecodes-sandbox.pages.dev.evil.example"),
        Some("https://a.b.livecodes-sandbox.pages.dev"),
        Some("https://-bad.livecodes-sandbox.pages.dev"),
        Some("https://evil.example"),
    ] {
        assert!(
            !is_allowed_bootstrap_origin(bad),
            "expected origin to be rejected: {bad:?}"
        );
    }
}

#[tokio::test]
async fn test_livecodes_cors_preflight_login_status_logout_and_csrf_guards() {
    let dir = TestDir::new("bootstrap-local");
    dir.write_config(&format!(
        "[remote]\nenabled = true\nport = 0\npassword = \"{VALID_PASSWORD}\"\n"
    ));

    let mgr = ServerManager::new(dir.opts(true)).expect("ServerManager::new");
    let mut remote_cfg = mgr.config().remote;
    remote_cfg.port = 0;
    let handle = spawn_remote_http(&remote_cfg, Arc::clone(&mgr))
        .await
        .expect("spawn_remote_http");
    let addr = handle.bound_addr();
    let same_origin = format!("http://{addr}");
    let sandbox = LIVECODES_SANDBOX_ORIGIN;

    // 1. OPTIONS preflight on /_remote/* and static assets
    for path in ["/_remote/login", "/_remote/status", "/_remote/logout", "/index.html"] {
        let (st, hdrs, _) =
            send_http(addr, Method::OPTIONS, path, &[("Origin", sandbox)], "").await;
        assert_eq!(st, StatusCode::NO_CONTENT, "preflight for {path}");
        assert_eq!(
            hdrs.get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some(sandbox)
        );
        assert!(hdrs.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
        let allow_hdrs = hdrs
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(allow_hdrs.contains("Authorization"));
        assert!(allow_hdrs.contains("X-Dorat-Bootstrap"));
    }

    // Untrusted origin preflight must NOT emit ACAO.
    let (st_evil, hdrs_evil, _) = send_http(
        addr,
        Method::OPTIONS,
        "/_remote/login",
        &[("Origin", "https://evil.example")],
        "",
    )
    .await;
    assert_ne!(st_evil, StatusCode::NO_CONTENT);
    assert!(hdrs_evil.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    // 2. Obtain a valid same-origin cookie session for CSRF tests.
    let login_body = serde_json::json!({ "password": VALID_PASSWORD }).to_string();
    let (st_cookie, hdrs_cookie, body_cookie) = send_http(
        addr,
        Method::POST,
        "/_remote/login",
        &[("Origin", &same_origin), ("Content-Type", "application/json")],
        &login_body,
    )
    .await;
    assert_eq!(st_cookie, StatusCode::OK);
    let cookie_pair = extract_cookie_pair(&hdrs_cookie);
    let cookie_login_json: serde_json::Value = serde_json::from_slice(&body_cookie).unwrap();
    assert!(cookie_login_json.get("session_token").is_none());

    // 3. Cross-origin login without X-Dorat-Bootstrap: 1 -> 403.
    let (st_no_hdr, _, _) = send_http(
        addr,
        Method::POST,
        "/_remote/login",
        &[("Origin", sandbox), ("Content-Type", "application/json")],
        &login_body,
    )
    .await;
    assert_eq!(st_no_hdr, StatusCode::FORBIDDEN);

    // 4. Cross-origin login WITH X-Dorat-Bootstrap: 1 -> 200 with session_token, no Set-Cookie, no ACAC.
    let (st_bs, hdrs_bs, body_bs) = send_http(
        addr,
        Method::POST,
        "/_remote/login",
        &[
            ("Origin", sandbox),
            ("Content-Type", "application/json"),
            ("X-Dorat-Bootstrap", "1"),
        ],
        &login_body,
    )
    .await;
    assert_eq!(st_bs, StatusCode::OK);
    assert_eq!(
        hdrs_bs
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some(sandbox)
    );
    assert!(hdrs_bs.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
    assert!(hdrs_bs.get(header::SET_COOKIE).is_none());
    let bs_json: serde_json::Value = serde_json::from_slice(&body_bs).unwrap();
    assert_eq!(bs_json["ok"], true);
    let bearer_tok = bs_json["session_token"].as_str().unwrap().to_string();

    // 5. Status accepts Bearer from LiveCodes origin, rejects Cookie from LiveCodes origin.
    let auth_header = format!("Bearer {bearer_tok}");
    let (st_b, hdrs_b, body_b) = send_http(
        addr,
        Method::GET,
        "/_remote/status",
        &[("Origin", sandbox), ("Authorization", &auth_header)],
        "",
    )
    .await;
    assert_eq!(st_b, StatusCode::OK);
    assert!(hdrs_b.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
    let status_b: serde_json::Value = serde_json::from_slice(&body_b).unwrap();
    assert_eq!(status_b["authenticated"], true);
    assert!(status_b["theme"].is_object());

    let (_, _, body_csrf) = send_http(
        addr,
        Method::GET,
        "/_remote/status",
        &[("Origin", sandbox), ("Cookie", &cookie_pair)],
        "",
    )
    .await;
    let status_csrf: serde_json::Value = serde_json::from_slice(&body_csrf).unwrap();
    assert_eq!(status_csrf["authenticated"], false);

    // 6. WS CSRF & subprotocol auth.
    let ws_url = format!("ws://{addr}/ws");
    // Cross-origin Cookie WS -> 403
    let err_cookie_ws = connect_async(build_ws_request(
        &ws_url,
        &[("Origin", sandbox), ("Cookie", &cookie_pair)],
    ))
    .await
    .unwrap_err();
    match err_cookie_ws {
        tokio_tungstenite::tungstenite::Error::Http(r) => assert_eq!(r.status(), StatusCode::FORBIDDEN),
        other => panic!("expected HTTP 403, got {other:?}"),
    }

    // Invalid subprotocol token + valid Cookie -> 401 (no fallback!)
    let err_bad_tok = connect_async(build_ws_request(
        &ws_url,
        &[
            ("Origin", sandbox),
            ("Cookie", &cookie_pair),
            ("Sec-WebSocket-Protocol", "dorat.v1, dorat.token.not-valid"),
        ],
    ))
    .await
    .unwrap_err();
    match err_bad_tok {
        tokio_tungstenite::tungstenite::Error::Http(r) => {
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED)
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }

    // Valid subprotocol token + untrusted origin -> 403
    let valid_subproto = format!("dorat.v1, dorat.token.{bearer_tok}");
    let err_evil_ws = connect_async(build_ws_request(
        &ws_url,
        &[
            ("Origin", "https://evil.example"),
            ("Sec-WebSocket-Protocol", &valid_subproto),
        ],
    ))
    .await
    .unwrap_err();
    match err_evil_ws {
        tokio_tungstenite::tungstenite::Error::Http(r) => assert_eq!(r.status(), StatusCode::FORBIDDEN),
        other => panic!("expected HTTP 403, got {other:?}"),
    }

    // Valid subprotocol token + LiveCodes origin -> 101 echoing dorat.v1, ClientKind clamped to Web
    let (mut ws, resp) = connect_async(build_ws_request(
        &ws_url,
        &[
            ("Origin", sandbox),
            ("Sec-WebSocket-Protocol", &valid_subproto),
        ],
    ))
    .await
    .expect("bootstrap WS connect");
    assert_eq!(
        resp.headers()
            .get(header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|v| v.to_str().ok()),
        Some("dorat.v1")
    );
    ws.send(Message::Binary(
        try_encode_frame(&make_hello_frame(ClientKind::LocalDesktop)).unwrap(),
    ))
    .await
    .unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    if let Message::Binary(bin) = msg {
        let frames = decode_wire_packet(&bin).unwrap();
        let got_welcome = frames.iter().any(|f| {
            matches!(f, WireFrame::ControlJson(raw)
                if matches!(serde_json::from_str::<ServerControl>(raw), Ok(ServerControl::Welcome { is_local: false, .. })))
        });
        assert!(got_welcome, "expected Welcome with is_local: false");
    } else {
        panic!("expected binary Welcome frame");
    }

    // 7. Logout revokes Bearer only; Cookie session remains valid!
    let (st_lo, _, _) = send_http(
        addr,
        Method::POST,
        "/_remote/logout",
        &[
            ("Origin", sandbox),
            ("Authorization", &auth_header),
            ("Cookie", &cookie_pair),
        ],
        "",
    )
    .await;
    assert_eq!(st_lo, StatusCode::OK);
    let (_, _, st_after_lo) = send_http(
        addr,
        Method::GET,
        "/_remote/status",
        &[("Origin", sandbox), ("Authorization", &auth_header)],
        "",
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&st_after_lo).unwrap()["authenticated"],
        false
    );
    let (_, _, cookie_still_ok) = send_http(
        addr,
        Method::GET,
        "/_remote/status",
        &[("Origin", &same_origin), ("Cookie", &cookie_pair)],
        "",
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&cookie_still_ok).unwrap()["authenticated"],
        true
    );

    // 8. Static web asset returns CORS header and Vary: Accept-Encoding, Origin without ACAC.
    let (st_idx, hdrs_idx, _) =
        send_http(addr, Method::GET, "/index.html", &[("Origin", sandbox)], "").await;
    assert_eq!(st_idx, StatusCode::OK);
    assert_eq!(
        hdrs_idx
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some(sandbox)
    );
    assert!(hdrs_idx.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
    let vary = hdrs_idx.get(header::VARY).unwrap().to_str().unwrap();
    assert!(vary.to_ascii_lowercase().contains("origin"));

    handle.shutdown();
    mgr.shutdown_async().await;
}

#[tokio::test]
async fn test_wss_bootstrap_across_cloudflare_and_ssh_tunnels() {
    let dir = TestDir::new("bootstrap-tunnels");
    dir.write_config(&format!(
        "[remote]\nenabled = true\nport = 0\npassword = \"{VALID_PASSWORD}\"\n"
    ));

    let mgr = ServerManager::new(dir.opts(false)).expect("ServerManager::new");
    mgr.reload_config().await;
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutting_down = Arc::new(AtomicBool::new(false));
    let origin = Arc::new(ServerTunnelOrigin::new(
        Arc::clone(&mgr),
        shutdown_rx,
        shutting_down,
    ));
    let sandbox = LIVECODES_SANDBOX_ORIGIN;
    let login_body = serde_json::json!({ "password": VALID_PASSWORD }).to_string();

    // A. CloudflareTunnel (handle_http + handle_websocket)
    let cf_host = "demo.trycloudflare.com";
    let mut preflight_hdrs = HeaderMap::new();
    preflight_hdrs.insert(header::ORIGIN, HeaderValue::from_static(sandbox));
    let preflight_resp = origin
        .handle_http(TunnelHttpRequest {
            public_hostname: cf_host.to_string(),
            method: Method::OPTIONS,
            uri: Uri::from_static("/_remote/login"),
            headers: preflight_hdrs,
            body: Bytes::new(),
        })
        .await;
    assert_eq!(preflight_resp.status, StatusCode::NO_CONTENT);
    assert_eq!(
        preflight_resp
            .headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some(sandbox)
    );
    assert!(
        preflight_resp
            .headers
            .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .is_none()
    );

    let mut login_hdrs = HeaderMap::new();
    login_hdrs.insert(header::ORIGIN, HeaderValue::from_static(sandbox));
    login_hdrs.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    login_hdrs.insert("x-dorat-bootstrap", HeaderValue::from_static("1"));
    let login_resp = origin
        .handle_http(TunnelHttpRequest {
            public_hostname: cf_host.to_string(),
            method: Method::POST,
            uri: Uri::from_static("/_remote/login"),
            headers: login_hdrs,
            body: Bytes::from(login_body.clone()),
        })
        .await;
    assert_eq!(login_resp.status, StatusCode::OK);
    assert!(login_resp.headers.get(header::SET_COOKIE).is_none());
    let cf_tok = serde_json::from_slice::<serde_json::Value>(&login_resp.body).unwrap()
        ["session_token"]
        .as_str()
        .unwrap()
        .to_string();

    let mut ws_hdrs = HeaderMap::new();
    ws_hdrs.insert(header::ORIGIN, HeaderValue::from_static(sandbox));
    ws_hdrs.insert(
        header::SEC_WEBSOCKET_VERSION,
        HeaderValue::from_static("13"),
    );
    ws_hdrs.insert(
        header::SEC_WEBSOCKET_KEY,
        HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="),
    );
    ws_hdrs.insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_str(&format!("dorat.v1, dorat.token.{cf_tok}")).unwrap(),
    );
    let decision = origin
        .handle_websocket(TunnelWsRequest {
            public_hostname: cf_host.to_string(),
            method: Method::GET,
            uri: Uri::from_static("/ws"),
            headers: ws_hdrs,
        })
        .await;
    match decision {
        TunnelWsDecision::Accept { response, .. } => {
            assert_eq!(response.status, StatusCode::SWITCHING_PROTOCOLS);
            assert_eq!(
                response
                    .headers
                    .get(header::SEC_WEBSOCKET_PROTOCOL)
                    .and_then(|v| v.to_str().ok()),
                Some("dorat.v1")
            );
        }
        TunnelWsDecision::Reject(r) => panic!("expected Accept over CloudflareTunnel, got {}", r.status),
    }

    // Reject Cookie WS over CloudflareTunnel with LiveCodes Origin.
    let cookie_tok = mgr.auth_guard().issue_session().unwrap();
    let mut bad_ws_hdrs = HeaderMap::new();
    bad_ws_hdrs.insert(header::ORIGIN, HeaderValue::from_static(sandbox));
    bad_ws_hdrs.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("dorat_session={cookie_tok}")).unwrap(),
    );
    bad_ws_hdrs.insert(
        header::SEC_WEBSOCKET_VERSION,
        HeaderValue::from_static("13"),
    );
    bad_ws_hdrs.insert(
        header::SEC_WEBSOCKET_KEY,
        HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="),
    );
    match origin
        .handle_websocket(TunnelWsRequest {
            public_hostname: cf_host.to_string(),
            method: Method::GET,
            uri: Uri::from_static("/ws"),
            headers: bad_ws_hdrs,
        })
        .await
    {
        TunnelWsDecision::Reject(r) => assert_eq!(r.status, StatusCode::FORBIDDEN),
        TunnelWsDecision::Accept { .. } => panic!("must reject cross-origin cookie WS"),
    }

    // B. SshTunnel across tunnl.gg, tunl.online, and localhost.run via serve_http1_stream
    for ssh_host in ["demo.tunnl.gg", "demo.tunl.online", "demo.localhost.run"] {
        // Preflight
        let (c_pre, s_pre) = tokio::io::duplex(64 * 1024);
        let o_pre = Arc::clone(&origin);
        tokio::spawn(async move {
            o_pre.serve_http1_stream(ssh_host.to_string(), Box::new(s_pre)).await;
        });
        let (mut sender, conn) = http1::handshake(TokioIo::new(c_pre)).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method(Method::OPTIONS)
            .uri("/_remote/login")
            .header(header::HOST, ssh_host)
            .header(header::ORIGIN, sandbox)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT, "SSH preflight {ssh_host}");
        assert_eq!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some(sandbox)
        );
        assert!(resp.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());

        // Login with X-Dorat-Bootstrap: 1
        let (c_log, s_log) = tokio::io::duplex(64 * 1024);
        let o_log = Arc::clone(&origin);
        tokio::spawn(async move {
            o_log.serve_http1_stream(ssh_host.to_string(), Box::new(s_log)).await;
        });
        let (mut sender, conn) = http1::handshake(TokioIo::new(c_log)).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method(Method::POST)
            .uri("/_remote/login")
            .header(header::HOST, ssh_host)
            .header(header::ORIGIN, sandbox)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-dorat-bootstrap", "1")
            .body(Full::new(Bytes::from(login_body.clone())))
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "SSH login {ssh_host}");
        assert!(resp.headers().get(header::SET_COOKIE).is_none());
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let ssh_tok = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["session_token"]
            .as_str()
            .unwrap()
            .to_string();

        // WS handshake over SSH reverse tunnel with subprotocol token
        let (c_ws, s_ws) = tokio::io::duplex(64 * 1024);
        let o_ws = Arc::clone(&origin);
        tokio::spawn(async move {
            o_ws.serve_http1_stream(ssh_host.to_string(), Box::new(s_ws)).await;
        });
        let ws_url = format!("ws://{ssh_host}/ws");
        let (mut ws, ws_resp) = client_async(
            build_ws_request(
                &ws_url,
                &[
                    ("Origin", sandbox),
                    ("Sec-WebSocket-Protocol", &format!("dorat.v1, dorat.token.{ssh_tok}")),
                ],
            ),
            c_ws,
        )
        .await
        .unwrap_or_else(|e| panic!("SSH WS connect {ssh_host}: {e}"));
        assert_eq!(
            ws_resp
                .headers()
                .get(header::SEC_WEBSOCKET_PROTOCOL)
                .and_then(|v| v.to_str().ok()),
            Some("dorat.v1"),
            "SSH WS must echo dorat.v1 for {ssh_host}"
        );
        ws.send(Message::Binary(
            try_encode_frame(&make_hello_frame(ClientKind::Web)).unwrap(),
        ))
        .await
        .unwrap();
        let frame_msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Binary(bin) = frame_msg {
            let frames = decode_wire_packet(&bin).unwrap();
            let got_welcome = frames.iter().any(|f| {
                matches!(f, WireFrame::ControlJson(raw)
                    if matches!(serde_json::from_str::<ServerControl>(raw), Ok(ServerControl::Welcome { is_local: false, theme: Some(_), .. })))
            });
            assert!(got_welcome, "SSH WS {ssh_host} must receive Welcome with theme");
        } else {
            panic!("expected binary Welcome frame for {ssh_host}");
        }
    }

    mgr.shutdown_async().await;
}
