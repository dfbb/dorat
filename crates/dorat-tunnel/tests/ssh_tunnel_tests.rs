//! Offline SSH parser, 4-way race orchestrator, and loopback `russh::server` integration tests,
//! plus an `#[ignore]` live 3-provider SSH smoke test.

use std::borrow::Cow;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use dorat_core::protocol::{RemoteTunnelState, TunnelLogEntry, TunnelProvider, TunnelStage};
use dorat_tunnel::capnp_wire::{
    ConnectionDetails, ConnectionError, ConnectionResponse, METHOD_REGISTER_CONNECTION,
    REGISTRATION_SERVER_INTERFACE_ID, RpcMessage, decode_rpc_message, encode_bootstrap_return,
    encode_register_connection_return, read_framed_message, write_framed_message,
};
use dorat_tunnel::quic::{EDGE_ALPN, EDGE_SNI, ensure_crypto_provider, ring_crypto_provider};
use dorat_tunnel::rpc::MAX_RPC_FRAME_BYTES;
use dorat_tunnel::ssh::{
    RusshTunnelProvider, SshAuthKind, SshProviderProfile, SshTunnelConfig, SshTunnelProvider,
    SshTunnelSession, default_ssh_providers, parse_provider_url,
};
use dorat_tunnel::stream::{MAX_CONCURRENT_STREAMS, TunnelIoStream};
use dorat_tunnel::{
    QuickTunnelCredentials, SupervisorTimings, TunnelBackend, TunnelError, TunnelEvent,
    TunnelHttpRequest, TunnelHttpResponse, TunnelOrigin, TunnelWsDecision, TunnelWsRequest,
    spawn_quick_tunnel_with_backend,
};
use http::{HeaderMap, StatusCode};
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{HashAlg, PrivateKey};
use russh::server::{self, Auth, Msg as ServerMsg, Server as _, Session as ServerSession};
use russh::{Channel, ChannelId, ChannelOpenFailure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};

// ============================================================================
// 1. Parser & URL Allowlist Unit Tests
// ============================================================================

#[test]
fn test_parser_tunnl_gg_json_and_traps() {
    // Non-tunnel events and upgrade/docs URL traps must be ignored.
    assert_eq!(
        parse_provider_url(
            TunnelProvider::TunnlGg,
            r#"{"event":"banner","url":"https://tunnl.gg/upgrade"}"#,
        ),
        None
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::TunnlGg,
            r#"{"event":"tunnel","url":"https://tunnl.gg"}"#,
        ),
        None
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::TunnlGg,
            r#"{"event":"tunnel","url":"https://evil.example.com"}"#,
        ),
        None
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::TunnlGg,
            r#"{"event":"tunnel","url":"https://bright-fox.tunnl.gg:8443"}"#,
        ),
        None
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::TunnlGg,
            r#"{"event":"tunnel","url":"https://bright-fox.tunnl.gg/path"}"#,
        ),
        None
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::TunnlGg,
            r#"{"event":"tunnel","url":"https://user@bright-fox.tunnl.gg"}"#,
        ),
        None
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::TunnlGg,
            r#"{"event":"tunnel","url":"http://bright-fox.tunnl.gg"}"#,
        ),
        None
    );

    // Valid tunnel URLs (plain, explicit :443, single trailing slash, mixed case).
    assert_eq!(
        parse_provider_url(
            TunnelProvider::TunnlGg,
            r#"{"event":"tunnel","url":"https://Bright-Fox-42.tunnl.gg"}"#,
        ),
        Some("bright-fox-42.tunnl.gg".to_string())
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::TunnlGg,
            r#"{"event":"tunnel","url":"https://bright-fox-42.tunnl.gg:443/"}"#,
        ),
        Some("bright-fox-42.tunnl.gg".to_string())
    );
}

#[test]
fn test_parser_tunl_online_ansi_box_and_inspector_trap() {
    // Inspector URL with path must be rejected (and must not truncate at '/').
    let inspector_line =
        "│  \x1b[90mInspector:\x1b[0m  https://calm-owl.tunl.online/inspect/9a8b7c  │";
    assert_eq!(
        parse_provider_url(TunnelProvider::TunlOnline, inspector_line),
        None
    );

    // Apex domain and non-443 port rejected.
    assert_eq!(
        parse_provider_url(TunnelProvider::TunlOnline, "│ https://tunl.online │"),
        None
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::TunlOnline,
            "│ https://calm-owl.tunl.online:8443 │",
        ),
        None
    );

    // Real ANSI + box-drawing line with public URL succeeds.
    let public_line =
        "│  \x1b[1mForwarding:\x1b[0m \x1b[32mhttps://Calm-Owl-9.tunl.online\x1b[0m -> localhost:80 │";
    assert_eq!(
        parse_provider_url(TunnelProvider::TunlOnline, public_line),
        Some("calm-owl-9.tunl.online".to_string())
    );

    // Line containing both inspector URL first and valid public URL second picks the valid one.
    let dual_line =
        "Inspector https://calm-owl.tunl.online/inspect/1 | Public https://calm-owl.tunl.online:443/";
    assert_eq!(
        parse_provider_url(TunnelProvider::TunlOnline, dual_line),
        Some("calm-owl.tunl.online".to_string())
    );
}

#[test]
fn test_parser_localhost_run_cloudevents_banner_and_traps() {
    // Banner, QR code, and non-registered events ignored.
    assert_eq!(
        parse_provider_url(
            TunnelProvider::LocalhostRun,
            "Follow us on twitter: https://twitter.com/localhost_run",
        ),
        None
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::LocalhostRun,
            r#"{"type":"run.localhost.tunnel.info","data":{"address":"abc.lhr.life"}}"#,
        ),
        None
    );

    // Denied admin host and apex domain rejected.
    assert_eq!(
        parse_provider_url(
            TunnelProvider::LocalhostRun,
            r#"{"type":"run.localhost.tunnel.registered","data":{"address":"admin.localhost.run"}}"#,
        ),
        None
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::LocalhostRun,
            r#"{"type":"run.localhost.tunnel.registered","data":{"address":"localhost.run"}}"#,
        ),
        None
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::LocalhostRun,
            r#"{"type":"run.localhost.tunnel.registered","data":{"address":"abc.lhr.life:8443"}}"#,
        ),
        None
    );

    // Valid CloudEvents payloads for *.lhr.life and *.localhost.run accepted.
    assert_eq!(
        parse_provider_url(
            TunnelProvider::LocalhostRun,
            r#"{"specversion":"1.0","type":"run.localhost.tunnel.registered","data":{"address":"1a2b3c4d5e6f.lhr.life"}}"#,
        ),
        Some("1a2b3c4d5e6f.lhr.life".to_string())
    );
    assert_eq!(
        parse_provider_url(
            TunnelProvider::LocalhostRun,
            r#"{"type":"run.localhost.tunnel.registered","data":{"address":"MySub.localhost.run"}}"#,
        ),
        Some("mysub.localhost.run".to_string())
    );
}

// ============================================================================
// Shared Test Helpers for 4-Way Race Orchestrator Tests
// ============================================================================

struct NoopOrigin;

impl TunnelOrigin for NoopOrigin {
    fn handle_http(
        &self,
        _req: TunnelHttpRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelHttpResponse> + Send>> {
        Box::pin(async {
            TunnelHttpResponse::new(StatusCode::OK, HeaderMap::new(), Bytes::from_static(b"ok"))
        })
    }

    fn handle_websocket(
        &self,
        _req: TunnelWsRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelWsDecision> + Send>> {
        Box::pin(async {
            TunnelWsDecision::Reject(TunnelHttpResponse::new(
                StatusCode::FORBIDDEN,
                HeaderMap::new(),
                Bytes::new(),
            ))
        })
    }
}

struct EventCollector {
    states: Mutex<Vec<RemoteTunnelState>>,
    logs: Mutex<Vec<TunnelLogEntry>>,
    notify: Notify,
}

impl EventCollector {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            states: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
            notify: Notify::new(),
        })
    }

    fn callback(self: &Arc<Self>) -> Arc<dyn Fn(TunnelEvent) + Send + Sync> {
        let this = Arc::clone(self);
        Arc::new(move |ev| {
            match ev {
                TunnelEvent::StateChanged(st) => this.states.lock().unwrap().push(st),
                TunnelEvent::Log(log) => this.logs.lock().unwrap().push(log),
            }
            this.notify.notify_waiters();
        })
    }

    async fn wait_for_state(
        &self,
        timeout: Duration,
        mut pred: impl FnMut(&RemoteTunnelState) -> bool,
    ) -> RemoteTunnelState {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(found) = self.states.lock().unwrap().iter().find(|s| pred(s)).cloned() {
                return found;
            }
            let now = tokio::time::Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for state; observed states: {:?}",
                *self.states.lock().unwrap()
            );
            let _ = tokio::time::timeout(deadline - now, self.notify.notified()).await;
        }
    }

    fn states(&self) -> Vec<RemoteTunnelState> {
        self.states.lock().unwrap().clone()
    }
}

struct MockCert {
    cert_pem: Vec<u8>,
    server_config: quinn::ServerConfig,
}

fn generate_mock_edge_cert() -> MockCert {
    ensure_crypto_provider();
    let certified =
        rcgen::generate_simple_self_signed(vec![EDGE_SNI.to_string()]).expect("rcgen cert");
    let cert_pem = certified.cert.pem().into_bytes();
    let cert_der = rustls::pki_types::CertificateDer::from(certified.cert.der().to_vec());
    let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()),
    );

    let mut tls = rustls::ServerConfig::builder_with_provider(ring_crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .expect("server rustls config");
    tls.alpn_protocols = vec![EDGE_ALPN.to_vec()];

    let quic_server_crypto =
        quinn::crypto::rustls::QuicServerConfig::try_from(tls).expect("quinn server crypto");
    let server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_server_crypto));
    MockCert {
        cert_pem,
        server_config,
    }
}

fn bind_mock_edge_endpoint(server_config: quinn::ServerConfig) -> (quinn::Endpoint, SocketAddr) {
    let endpoint =
        quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).expect("server bind");
    let addr = endpoint.local_addr().expect("local addr");
    (endpoint, addr)
}

fn sample_creds(hostname: &str, id_byte: u8) -> QuickTunnelCredentials {
    QuickTunnelCredentials {
        tunnel_id: [id_byte; 16],
        account_tag: "mock-acct".to_string(),
        tunnel_secret: b"mock-secret-24-bytes-xyz".to_vec(),
        hostname: hostname.to_string(),
    }
}

async fn perform_mock_control_handshake(
    ctrl_send: &mut quinn::SendStream,
    ctrl_recv: &mut quinn::RecvStream,
    reg_response: ConnectionResponse,
) {
    let f0 = read_framed_message(ctrl_recv, MAX_RPC_FRAME_BYTES)
        .await
        .expect("bootstrap frame");
    assert_eq!(
        decode_rpc_message(&f0).unwrap(),
        RpcMessage::Bootstrap { question_id: 0 }
    );
    write_framed_message(ctrl_send, &encode_bootstrap_return(0, 0))
        .await
        .unwrap();
    let _ = read_framed_message(ctrl_recv, MAX_RPC_FRAME_BYTES)
        .await
        .expect("finish(0)");

    let f2 = read_framed_message(ctrl_recv, MAX_RPC_FRAME_BYTES)
        .await
        .expect("register call");
    assert!(matches!(
        decode_rpc_message(&f2).unwrap(),
        RpcMessage::Call(c) if c.interface_id == REGISTRATION_SERVER_INTERFACE_ID && c.method_id == METHOD_REGISTER_CONNECTION
    ));
    write_framed_message(
        ctrl_send,
        &encode_register_connection_return(1, &reg_response),
    )
    .await
    .unwrap();
    let _ = read_framed_message(ctrl_recv, MAX_RPC_FRAME_BYTES)
        .await
        .expect("finish(1)");
}

fn race_timings() -> SupervisorTimings {
    SupervisorTimings {
        provision_backoff_base: Duration::from_millis(20),
        provision_429_min_backoff: Duration::from_millis(40),
        outage_probe_interval: Duration::from_millis(120),
        outage_retry_in_secs: 60,
        reconnect_backoff_base: Duration::from_millis(15),
        reconnect_max_backoff: Duration::from_millis(80),
        reprovision_cooldown: Duration::from_millis(20),
        graceful_unregister_timeout: Duration::from_millis(250),
        quic_handshake_timeout: Duration::from_secs(3),
        edge_race_concurrency: 4,
        edge_race_stagger: Duration::from_millis(10),
        rpc_timeout: Duration::from_secs(3),
        max_reconnect_attempts: 2,
        max_provision_failures_before_error: 3,
        cloudflare_preference_window: Duration::from_millis(120),
        ssh_attempt_timeout: Duration::from_millis(400),
        ssh_keepalive_interval: Duration::from_secs(25),
        ssh_keepalive_max: 3,
        public_dns_initial_delay: Duration::from_millis(5),
        public_dns_poll_interval: Duration::from_millis(15),
        public_dns_timeout: Duration::from_millis(90),
    }
}

struct MockSshStats {
    connect_calls: AtomicUsize,
    activated: AtomicBool,
    shutdown_calls: AtomicUsize,
    dropped_in_flight: AtomicUsize,
}

impl MockSshStats {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            connect_calls: AtomicUsize::new(0),
            activated: AtomicBool::new(false),
            shutdown_calls: AtomicUsize::new(0),
            dropped_in_flight: AtomicUsize::new(0),
        })
    }
}

struct MockSshSession {
    provider: TunnelProvider,
    hostname: String,
    stats: Arc<MockSshStats>,
    closed_rx: watch::Receiver<Option<Result<(), String>>>,
}

impl SshTunnelSession for MockSshSession {
    fn provider(&self) -> TunnelProvider {
        self.provider
    }

    fn public_hostname(&self) -> &str {
        &self.hostname
    }

    fn public_url(&self) -> String {
        format!("https://{}:443", self.hostname)
    }

    fn initial_rtt_ms(&self) -> Option<u32> {
        Some(12)
    }

    fn activate(&self) {
        self.stats.activated.store(true, Ordering::SeqCst);
    }

    fn wait_closed(&self) -> Pin<Box<dyn Future<Output = Result<(), TunnelError>> + Send>> {
        let mut rx = self.closed_rx.clone();
        Box::pin(async move {
            loop {
                if let Some(outcome) = rx.borrow().clone() {
                    return match outcome {
                        Ok(()) => Ok(()),
                        Err(msg) => Err(TunnelError::SshClosed(msg)),
                    };
                }
                if rx.changed().await.is_err() {
                    return Err(TunnelError::SshClosed("mock ssh closed".into()));
                }
            }
        })
    }

    fn shutdown(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.stats.shutdown_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

enum MockSshBehavior {
    SucceedAfter {
        delay: Duration,
        hostname: String,
        close_after: Option<Duration>,
    },
    FailAfter {
        delay: Duration,
        msg: String,
    },
    HangForever,
}

struct MockSshProvider {
    provider: TunnelProvider,
    stats: Arc<MockSshStats>,
    script: Arc<dyn Fn(usize) -> MockSshBehavior + Send + Sync>,
}

impl MockSshProvider {
    fn new(
        provider: TunnelProvider,
        stats: Arc<MockSshStats>,
        script: impl Fn(usize) -> MockSshBehavior + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            provider,
            stats,
            script: Arc::new(script),
        })
    }
}

struct DropCounter(Arc<MockSshStats>, bool);
impl Drop for DropCounter {
    fn drop(&mut self) {
        if self.1 {
            self.0.dropped_in_flight.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl SshTunnelProvider for MockSshProvider {
    fn provider(&self) -> TunnelProvider {
        self.provider
    }

    fn connect(
        &self,
        _origin: Arc<dyn TunnelOrigin>,
        _config: SshTunnelConfig,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn SshTunnelSession>, TunnelError>> + Send>> {
        let idx = self.stats.connect_calls.fetch_add(1, Ordering::SeqCst);
        let behavior = (self.script)(idx);
        let provider = self.provider;
        let stats = Arc::clone(&self.stats);
        Box::pin(async move {
            let mut drop_guard = DropCounter(Arc::clone(&stats), true);
            match behavior {
                MockSshBehavior::SucceedAfter {
                    delay,
                    hostname,
                    close_after,
                } => {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    drop_guard.1 = false;
                    let (closed_tx, closed_rx) = watch::channel(None);
                    if let Some(d) = close_after {
                        tokio::spawn(async move {
                            tokio::time::sleep(d).await;
                            let _ = closed_tx.send(Some(Err("simulated ssh drop".into())));
                        });
                    } else {
                        // Keep sender alive until runtime drops or test finishes via leak-free task
                        // tied to closed_rx cancellation.
                        tokio::spawn(async move {
                            closed_tx.closed().await;
                        });
                    }
                    Ok(Box::new(MockSshSession {
                        provider,
                        hostname,
                        stats,
                        closed_rx,
                    }) as Box<dyn SshTunnelSession>)
                }
                MockSshBehavior::FailAfter { delay, msg } => {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    drop_guard.1 = false;
                    Err(TunnelError::SshConnect(msg))
                }
                MockSshBehavior::HangForever => std::future::pending().await,
            }
        })
    }
}

type AsyncProvisionFn = Box<
    dyn Fn(usize) -> Pin<Box<dyn Future<Output = Result<QuickTunnelCredentials, TunnelError>> + Send>>
        + Send
        + Sync,
>;

struct RaceBackend {
    provision_fn: AsyncProvisionFn,
    provision_calls: Arc<AtomicUsize>,
    edge_addrs: Vec<SocketAddr>,
    cert_pem: Option<Vec<u8>>,
    timings: SupervisorTimings,
    ssh_providers: Vec<Arc<dyn SshTunnelProvider>>,
}

impl TunnelBackend for RaceBackend {
    fn provision(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<QuickTunnelCredentials, TunnelError>> + Send>> {
        let idx = self.provision_calls.fetch_add(1, Ordering::SeqCst);
        (self.provision_fn)(idx)
    }

    fn discover_edge_addrs(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, TunnelError>> + Send>> {
        let addrs = self.edge_addrs.clone();
        Box::pin(async move { Ok(addrs) })
    }

    fn ssh_providers(&self) -> Vec<Arc<dyn SshTunnelProvider>> {
        self.ssh_providers.clone()
    }

    fn extra_root_certs_pem(&self) -> Option<Vec<u8>> {
        self.cert_pem.clone()
    }

    fn timings(&self) -> SupervisorTimings {
        self.timings.clone()
    }
}

// ============================================================================
// 2. Deterministic Offline 4-Way Race Orchestrator Tests
// ============================================================================

#[tokio::test]
async fn test_race_cloudflare_wins_aborts_ssh() {
    let cert = generate_mock_edge_cert();
    let (ep, edge_addr) = bind_mock_edge_endpoint(cert.server_config);
    let edge_task = tokio::spawn(async move {
        let conn = ep.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![1; 16],
                location_name: "SJC".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn.closed().await;
    });

    let ssh1_stats = MockSshStats::new();
    let ssh2_stats = MockSshStats::new();
    let ssh3_stats = MockSshStats::new();
    let backend = Arc::new(RaceBackend {
        provision_fn: Box::new(|_| {
            Box::pin(async { Ok(sample_creds("cf-win.trycloudflare.com", 1)) })
        }),
        provision_calls: Arc::new(AtomicUsize::new(0)),
        edge_addrs: vec![edge_addr],
        cert_pem: Some(cert.cert_pem),
        timings: race_timings(),
        ssh_providers: vec![
            MockSshProvider::new(TunnelProvider::TunnlGg, Arc::clone(&ssh1_stats), |_| {
                MockSshBehavior::HangForever
            }),
            MockSshProvider::new(TunnelProvider::TunlOnline, Arc::clone(&ssh2_stats), |_| {
                MockSshBehavior::HangForever
            }),
            MockSshProvider::new(
                TunnelProvider::LocalhostRun,
                Arc::clone(&ssh3_stats),
                |_| MockSshBehavior::HangForever,
            ),
        ],
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            ref public_url,
            ..
        } if public_url == "https://cf-win.trycloudflare.com:443"
    ));

    // All 3 hanging SSH candidates must have been aborted cleanly.
    assert_eq!(ssh1_stats.dropped_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(ssh2_stats.dropped_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(ssh3_stats.dropped_in_flight.load(Ordering::SeqCst), 1);
    assert!(!ssh1_stats.activated.load(Ordering::SeqCst));

    handle.shutdown().await;
    edge_task.await.unwrap();
}

#[tokio::test]
async fn test_race_ssh_standby_then_cloudflare_wins_within_window() {
    let cert = generate_mock_edge_cert();
    let (ep, edge_addr) = bind_mock_edge_endpoint(cert.server_config);
    let edge_task = tokio::spawn(async move {
        let conn = ep.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![2; 16],
                location_name: "LAX".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn.closed().await;
    });

    let ssh1_stats = MockSshStats::new();
    let ssh2_stats = MockSshStats::new();
    let ssh3_stats = MockSshStats::new();
    let mut timings = race_timings();
    timings.cloudflare_preference_window = Duration::from_millis(250);

    let backend = Arc::new(RaceBackend {
        provision_fn: Box::new(|_| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(70)).await;
                Ok(sample_creds("cf-within.trycloudflare.com", 2))
            })
        }),
        provision_calls: Arc::new(AtomicUsize::new(0)),
        edge_addrs: vec![edge_addr],
        cert_pem: Some(cert.cert_pem),
        timings,
        ssh_providers: vec![
            MockSshProvider::new(TunnelProvider::TunnlGg, Arc::clone(&ssh1_stats), |_| {
                MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(15),
                    hostname: "fast.tunnl.gg".into(),
                    close_after: None,
                }
            }),
            MockSshProvider::new(TunnelProvider::TunlOnline, Arc::clone(&ssh2_stats), |_| {
                MockSshBehavior::HangForever
            }),
            MockSshProvider::new(
                TunnelProvider::LocalhostRun,
                Arc::clone(&ssh3_stats),
                |_| MockSshBehavior::HangForever,
            ),
        ],
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            ref public_url,
            ..
        } if public_url == "https://cf-within.trycloudflare.com:443"
    ));

    // Standby SSH must never have been activated and must have been shut down when CF won;
    // the 2 slower SSH candidates must have been aborted when Standby entered.
    assert!(!ssh1_stats.activated.load(Ordering::SeqCst));
    assert_eq!(ssh1_stats.shutdown_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ssh2_stats.dropped_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(ssh3_stats.dropped_in_flight.load(Ordering::SeqCst), 1);

    handle.shutdown().await;
    edge_task.await.unwrap();
}

#[tokio::test]
async fn test_race_ssh_standby_promoted_immediately_on_cf_failure() {
    let ssh_stats = MockSshStats::new();
    let mut timings = race_timings();
    timings.cloudflare_preference_window = Duration::from_secs(5);

    let backend = Arc::new(RaceBackend {
        provision_fn: Box::new(|_| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Err(TunnelError::ProvisionNetwork("cf blocked".into()))
            })
        }),
        provision_calls: Arc::new(AtomicUsize::new(0)),
        edge_addrs: vec![],
        cert_pem: None,
        timings,
        ssh_providers: vec![MockSshProvider::new(
            TunnelProvider::TunlOnline,
            Arc::clone(&ssh_stats),
            |_| MockSshBehavior::SucceedAfter {
                delay: Duration::from_millis(10),
                hostname: "fast.tunl.online".into(),
                close_after: None,
            },
        )],
    });

    let collector = EventCollector::new();
    let started = tokio::time::Instant::now();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(2), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "standby SSH must promote immediately on CF failure without waiting for 5s preference window"
    );
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::TunlOnline),
            ref public_url,
            edge_colo: None,
            ..
        } if public_url == "https://fast.tunl.online:443"
    ));
    assert!(ssh_stats.activated.load(Ordering::SeqCst));

    handle.shutdown().await;
    assert_eq!(ssh_stats.shutdown_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_race_ssh_standby_promoted_when_cf_exceeds_preference_window() {
    let ssh_stats = MockSshStats::new();
    let mut timings = race_timings();
    timings.cloudflare_preference_window = Duration::from_millis(100);

    let backend = Arc::new(RaceBackend {
        provision_fn: Box::new(|_| Box::pin(std::future::pending())),
        provision_calls: Arc::new(AtomicUsize::new(0)),
        edge_addrs: vec![],
        cert_pem: None,
        timings,
        ssh_providers: vec![MockSshProvider::new(
            TunnelProvider::LocalhostRun,
            Arc::clone(&ssh_stats),
            |_| MockSshBehavior::SucceedAfter {
                delay: Duration::from_millis(15),
                hostname: "abc123.lhr.life".into(),
                close_after: None,
            },
        )],
    });

    let collector = EventCollector::new();
    let started = tokio::time::Instant::now();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(2), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(90) && elapsed < Duration::from_secs(1),
        "expected promotion right at 100ms preference window expiry, got {elapsed:?}"
    );
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::LocalhostRun),
            ref public_url,
            ..
        } if public_url == "https://abc123.lhr.life:443"
    ));
    assert!(ssh_stats.activated.load(Ordering::SeqCst));

    handle.shutdown().await;
}

#[tokio::test]
async fn test_race_cf_fails_fastest_of_three_ssh_wins() {
    let s1 = MockSshStats::new();
    let s2 = MockSshStats::new();
    let s3 = MockSshStats::new();

    let backend = Arc::new(RaceBackend {
        provision_fn: Box::new(|_| {
            Box::pin(async { Err(TunnelError::ProvisionNetwork("cf down".into())) })
        }),
        provision_calls: Arc::new(AtomicUsize::new(0)),
        edge_addrs: vec![],
        cert_pem: None,
        timings: race_timings(),
        ssh_providers: vec![
            MockSshProvider::new(TunnelProvider::TunnlGg, Arc::clone(&s1), |_| {
                MockSshBehavior::FailAfter {
                    delay: Duration::from_millis(10),
                    msg: "tunnl down".into(),
                }
            }),
            MockSshProvider::new(TunnelProvider::TunlOnline, Arc::clone(&s2), |_| {
                MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(35),
                    hostname: "winner.tunl.online".into(),
                    close_after: None,
                }
            }),
            MockSshProvider::new(TunnelProvider::LocalhostRun, Arc::clone(&s3), |_| {
                MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(200),
                    hostname: "slower.lhr.life".into(),
                    close_after: None,
                }
            }),
        ],
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(2), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::TunlOnline),
            ref public_url,
            ..
        } if public_url == "https://winner.tunl.online:443"
    ));
    assert!(s2.activated.load(Ordering::SeqCst));
    assert!(!s3.activated.load(Ordering::SeqCst));
    assert_eq!(s3.dropped_in_flight.load(Ordering::SeqCst), 1);

    handle.shutdown().await;
}

/// Review Focus #5: Standby SSH drops during the Cloudflare preference window while CF
/// hangs (sub-case A) or returned HTTP 429 Retry-After (sub-case B).
#[tokio::test]
async fn test_standby_drop_with_blackholed_cf_and_retry_after() {
    // Sub-case A: CF hangs forever, standby SSH connects at 10ms then drops at 30ms.
    // Must exit cycle at window expiry (100ms) instead of stalling forever, then succeed on cycle 2!
    {
        let ssh_stats = MockSshStats::new();
        let mut timings = race_timings();
        timings.cloudflare_preference_window = Duration::from_millis(100);
        timings.provision_backoff_base = Duration::from_millis(20);

        let backend = Arc::new(RaceBackend {
            provision_fn: Box::new(|_| Box::pin(std::future::pending())),
            provision_calls: Arc::new(AtomicUsize::new(0)),
            edge_addrs: vec![],
            cert_pem: None,
            timings,
            ssh_providers: vec![MockSshProvider::new(
                TunnelProvider::TunnlGg,
                Arc::clone(&ssh_stats),
                |attempt| {
                    if attempt == 0 {
                        MockSshBehavior::SucceedAfter {
                            delay: Duration::from_millis(10),
                            hostname: "flaky.tunnl.gg".into(),
                            close_after: Some(Duration::from_millis(20)),
                        }
                    } else {
                        MockSshBehavior::SucceedAfter {
                            delay: Duration::from_millis(10),
                            hostname: "stable.tunnl.gg".into(),
                            close_after: None,
                        }
                    }
                },
            )],
        });

        let collector = EventCollector::new();
        let started = tokio::time::Instant::now();
        let handle =
            spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

        let connected = collector
            .wait_for_state(Duration::from_secs(2), |s| {
                matches!(
                    s,
                    RemoteTunnelState::Connected { public_url, .. }
                    if public_url == "https://stable.tunnl.gg:443"
                )
            })
            .await;
        assert!(matches!(
            connected,
            RemoteTunnelState::Connected {
                provider: Some(TunnelProvider::TunnlGg),
                ..
            }
        ));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "blackholed CF must be aborted at preference window expiry after standby drop"
        );
        assert!(
            collector.states().iter().any(|s| matches!(
                s,
                RemoteTunnelState::Reconnecting {
                    provider: None,
                    stage: TunnelStage::Backoff,
                    ..
                }
            )),
            "must enter cycle backoff after standby drop"
        );
        handle.shutdown().await;
    }

    // Sub-case B: CF returns HTTP 429 with Retry-After (180ms), standby drops at 20ms ->
    // cycle retry MUST wait at least cf_retry_after (180ms) without spin-looping!
    {
        let ssh_stats = MockSshStats::new();
        let provision_calls = Arc::new(AtomicUsize::new(0));
        let mut timings = race_timings();
        timings.cloudflare_preference_window = Duration::from_millis(200);
        timings.provision_backoff_base = Duration::from_millis(10);

        let backend = Arc::new(RaceBackend {
            provision_fn: Box::new(|idx| {
                if idx == 0 {
                    Box::pin(async {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        Err(TunnelError::ProvisionHttpStatus {
                            status: 429,
                            message: "rate limited".into(),
                            retry_after: Some(Duration::from_millis(180)),
                            fatal: false,
                        })
                    })
                } else {
                    Box::pin(async { Err(TunnelError::ProvisionNetwork("still down".into())) })
                }
            }),
            provision_calls: Arc::clone(&provision_calls),
            edge_addrs: vec![],
            cert_pem: None,
            timings,
            ssh_providers: vec![MockSshProvider::new(
                TunnelProvider::TunnlGg,
                Arc::clone(&ssh_stats),
                |attempt| {
                    if attempt == 0 {
                        MockSshBehavior::SucceedAfter {
                            delay: Duration::from_millis(10),
                            hostname: "drop1.tunnl.gg".into(),
                            close_after: Some(Duration::from_millis(10)),
                        }
                    } else {
                        MockSshBehavior::SucceedAfter {
                            delay: Duration::from_millis(5),
                            hostname: "ok2.tunnl.gg".into(),
                            close_after: None,
                        }
                    }
                },
            )],
        });

        let collector = EventCollector::new();
        let started = tokio::time::Instant::now();
        let handle =
            spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

        let _connected = collector
            .wait_for_state(Duration::from_secs(2), |s| {
                matches!(
                    s,
                    RemoteTunnelState::Connected { public_url, .. }
                    if public_url == "https://ok2.tunnl.gg:443"
                )
            })
            .await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(190),
            "must respect cf_retry_after=180ms backoff (got {elapsed:?})"
        );
        assert_eq!(provision_calls.load(Ordering::SeqCst), 2);
        handle.shutdown().await;
    }
}

#[tokio::test]
async fn test_active_cf_drop_exhausts_retries_falls_back_to_ssh() {
    let cert = generate_mock_edge_cert();
    let (ep, edge_addr) = bind_mock_edge_endpoint(cert.server_config);
    let provision_calls = Arc::new(AtomicUsize::new(0));
    let ssh_stats = MockSshStats::new();

    // Edge accepts initial CF connection, drops it after 30ms, then rejects next 2 fast retries.
    let edge_task = tokio::spawn(async move {
        let conn1 = ep.accept().await.unwrap().await.unwrap();
        let (mut s1, mut r1) = conn1.accept_bi().await.unwrap();
        perform_mock_control_handshake(
            &mut s1,
            &mut r1,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![1; 16],
                location_name: "SJC".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        conn1.close(1u32.into(), b"cf outage");

        for _ in 0..2 {
            let conn = ep.accept().await.unwrap().await.unwrap();
            let (mut s, mut r) = conn.accept_bi().await.unwrap();
            perform_mock_control_handshake(
                &mut s,
                &mut r,
                ConnectionResponse::Error(ConnectionError {
                    cause: "temporary outage".into(),
                    retry_after_ns: 0,
                    should_retry: true,
                }),
            )
            .await;
        }
    });

    let backend = Arc::new(RaceBackend {
        provision_fn: Box::new(|idx| {
            if idx == 0 {
                Box::pin(async { Ok(sample_creds("initial.trycloudflare.com", 9)) })
            } else {
                Box::pin(async { Err(TunnelError::ProvisionNetwork("cf api down".into())) })
            }
        }),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![edge_addr],
        cert_pem: Some(cert.cert_pem),
        timings: race_timings(),
        ssh_providers: vec![MockSshProvider::new(
            TunnelProvider::TunnlGg,
            Arc::clone(&ssh_stats),
            |attempt| {
                if attempt == 0 {
                    MockSshBehavior::HangForever
                } else {
                    MockSshBehavior::SucceedAfter {
                        delay: Duration::from_millis(15),
                        hostname: "fallback.tunnl.gg".into(),
                        close_after: None,
                    }
                }
            },
        )],
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(4), |s| {
            matches!(
                s,
                RemoteTunnelState::Connected {
                    provider: Some(TunnelProvider::TunnlGg),
                    public_url,
                    ..
                } if public_url == "https://fallback.tunnl.gg:443"
            )
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::TunnlGg),
            ..
        }
    ));

    // Verify fast reconnect preserved CF URL before falling back.
    assert!(collector.states().iter().any(|s| matches!(
        s,
        RemoteTunnelState::Reconnecting {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: Some(url),
            ..
        } if url == "https://initial.trycloudflare.com:443"
    )));

    handle.shutdown().await;
    edge_task.await.unwrap();
}

#[tokio::test]
async fn test_active_ssh_drop_reraces_preferring_cloudflare() {
    let cert = generate_mock_edge_cert();
    let (ep, edge_addr) = bind_mock_edge_endpoint(cert.server_config);
    let edge_task = tokio::spawn(async move {
        let conn = ep.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![5; 16],
                location_name: "NRT".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn.closed().await;
    });

    let ssh_stats = MockSshStats::new();
    let backend = Arc::new(RaceBackend {
        provision_fn: Box::new(|idx| {
            if idx == 0 {
                Box::pin(async { Err(TunnelError::ProvisionNetwork("cf temporarily down".into())) })
            } else {
                Box::pin(async { Ok(sample_creds("recovered-cf.trycloudflare.com", 5)) })
            }
        }),
        provision_calls: Arc::new(AtomicUsize::new(0)),
        edge_addrs: vec![edge_addr],
        cert_pem: Some(cert.cert_pem),
        timings: race_timings(),
        ssh_providers: vec![MockSshProvider::new(
            TunnelProvider::TunlOnline,
            Arc::clone(&ssh_stats),
            |attempt| {
                if attempt == 0 {
                    MockSshBehavior::SucceedAfter {
                        delay: Duration::from_millis(10),
                        hostname: "temp.tunl.online".into(),
                        close_after: Some(Duration::from_millis(45)),
                    }
                } else {
                    MockSshBehavior::HangForever
                }
            },
        )],
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    // First connects via SSH fallback...
    let _ssh_connected = collector
        .wait_for_state(Duration::from_secs(2), |s| {
            matches!(
                s,
                RemoteTunnelState::Connected {
                    provider: Some(TunnelProvider::TunlOnline),
                    ..
                }
            )
        })
        .await;

    // ...then SSH drops, re-races, and Cloudflare wins!
    let cf_connected = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(
                s,
                RemoteTunnelState::Connected {
                    provider: Some(TunnelProvider::Cloudflare),
                    public_url,
                    ..
                } if public_url == "https://recovered-cf.trycloudflare.com:443"
            )
        })
        .await;
    assert!(matches!(
        cf_connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            ..
        }
    ));

    handle.shutdown().await;
    edge_task.await.unwrap();
}

#[tokio::test]
async fn test_graceful_shutdown_during_race_standby_and_active_ssh() {
    // 1. Shutdown during active race
    {
        let ssh_stats = MockSshStats::new();
        let backend = Arc::new(RaceBackend {
            provision_fn: Box::new(|_| Box::pin(std::future::pending())),
            provision_calls: Arc::new(AtomicUsize::new(0)),
            edge_addrs: vec![],
            cert_pem: None,
            timings: race_timings(),
            ssh_providers: vec![MockSshProvider::new(
                TunnelProvider::TunnlGg,
                Arc::clone(&ssh_stats),
                |_| MockSshBehavior::HangForever,
            )],
        });
        let collector = EventCollector::new();
        let handle =
            spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());
        tokio::time::sleep(Duration::from_millis(25)).await;
        tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
            .await
            .expect("shutdown during race");
        assert_eq!(ssh_stats.dropped_in_flight.load(Ordering::SeqCst), 1);
    }

    // 2. Shutdown while SSH is in Standby waiting for CF preference window
    {
        let ssh_stats = MockSshStats::new();
        let mut timings = race_timings();
        timings.cloudflare_preference_window = Duration::from_secs(5);
        let backend = Arc::new(RaceBackend {
            provision_fn: Box::new(|_| Box::pin(std::future::pending())),
            provision_calls: Arc::new(AtomicUsize::new(0)),
            edge_addrs: vec![],
            cert_pem: None,
            timings,
            ssh_providers: vec![MockSshProvider::new(
                TunnelProvider::TunnlGg,
                Arc::clone(&ssh_stats),
                |_| MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(10),
                    hostname: "standby.tunnl.gg".into(),
                    close_after: None,
                },
            )],
        });
        let collector = EventCollector::new();
        let handle =
            spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
            .await
            .expect("shutdown during standby");
        assert!(!ssh_stats.activated.load(Ordering::SeqCst));
        assert_eq!(ssh_stats.shutdown_calls.load(Ordering::SeqCst), 1);
    }

    // 3. Shutdown while SSH is Active
    {
        let ssh_stats = MockSshStats::new();
        let backend = Arc::new(RaceBackend {
            provision_fn: Box::new(|_| {
                Box::pin(async { Err(TunnelError::ProvisionNetwork("cf down".into())) })
            }),
            provision_calls: Arc::new(AtomicUsize::new(0)),
            edge_addrs: vec![],
            cert_pem: None,
            timings: race_timings(),
            ssh_providers: vec![MockSshProvider::new(
                TunnelProvider::TunnlGg,
                Arc::clone(&ssh_stats),
                |_| MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(10),
                    hostname: "active.tunnl.gg".into(),
                    close_after: None,
                },
            )],
        });
        let collector = EventCollector::new();
        let handle =
            spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());
        collector
            .wait_for_state(Duration::from_secs(2), |s| {
                matches!(s, RemoteTunnelState::Connected { .. })
            })
            .await;
        tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
            .await
            .expect("shutdown during active ssh");
        assert!(ssh_stats.activated.load(Ordering::SeqCst));
        assert_eq!(ssh_stats.shutdown_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            collector.states().last(),
            Some(&RemoteTunnelState::Disabled)
        );
    }
}

// ============================================================================
// 3. Loopback `russh::server` Mock SSH Gateway Tests
// ============================================================================

#[derive(Clone)]
struct MockSshServerBehavior {
    auth_mode: SshAuthKind,
    banner_chunks: Vec<(bool, String)>,
    handle_tx: Arc<Mutex<Option<oneshot::Sender<server::Handle>>>>,
}

struct MockSshServer {
    behavior: MockSshServerBehavior,
}

struct MockSshServerHandler {
    behavior: MockSshServerBehavior,
    kbd_round: usize,
}

impl server::Server for MockSshServer {
    type Handler = MockSshServerHandler;

    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> Self::Handler {
        MockSshServerHandler {
            behavior: self.behavior.clone(),
            kbd_round: 0,
        }
    }
}

impl server::Handler for MockSshServerHandler {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        match self.behavior.auth_mode {
            SshAuthKind::None => Ok(Auth::Accept),
            SshAuthKind::KeyboardInteractiveEmpty => Ok(Auth::reject()),
        }
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _user: &str,
        _submethods: &str,
        response: Option<server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        if self.behavior.auth_mode != SshAuthKind::KeyboardInteractiveEmpty {
            return Ok(Auth::reject());
        }
        match self.kbd_round {
            0 => {
                self.kbd_round = 1;
                Ok(Auth::Partial {
                    name: Cow::Borrowed("tunl-auth"),
                    instructions: Cow::Borrowed("press enter"),
                    prompts: Cow::Borrowed(&[
                        (Cow::Borrowed("prompt1: "), false),
                        (Cow::Borrowed("prompt2: "), true),
                    ]),
                })
            }
            _ => {
                let answers: Vec<Bytes> = response.map(|r| r.collect()).unwrap_or_default();
                if answers.len() == 2 && answers.iter().all(|a| a.is_empty()) {
                    Ok(Auth::Accept)
                } else {
                    Ok(Auth::reject())
                }
            }
        }
    }

    async fn tcpip_forward(
        &mut self,
        _address: &str,
        port: &mut u32,
        session: &mut ServerSession,
    ) -> Result<bool, Self::Error> {
        if *port == 0 {
            *port = 80;
        }
        if let Some(tx) = self.behavior.handle_tx.lock().unwrap().take() {
            let _ = tx.send(session.handle());
        }
        Ok(true)
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<ServerMsg>,
        reply: server::ChannelOpenHandle,
        _session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        _data: &[u8],
        session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        for (is_stderr, chunk) in &self.behavior.banner_chunks {
            if *is_stderr {
                session.extended_data(channel, 1, Bytes::copy_from_slice(chunk.as_bytes()))?;
            } else {
                session.data(channel, Bytes::copy_from_slice(chunk.as_bytes()))?;
            }
        }
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        for (is_stderr, chunk) in &self.behavior.banner_chunks {
            if *is_stderr {
                session.extended_data(channel, 1, Bytes::copy_from_slice(chunk.as_bytes()))?;
            } else {
                session.data(channel, Bytes::copy_from_slice(chunk.as_bytes()))?;
            }
        }
        Ok(())
    }
}

async fn spawn_mock_ssh_server_chunks(
    seed: [u8; 32],
    auth_mode: SshAuthKind,
    banner_chunks: Vec<(bool, String)>,
) -> (
    SocketAddr,
    String,
    oneshot::Receiver<server::Handle>,
    tokio::task::JoinHandle<()>,
) {
    let keypair = Ed25519Keypair::from_seed(&seed);
    let private_key = PrivateKey::from(keypair);
    let fingerprint = private_key
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();

    let cfg = Arc::new(server::Config {
        keys: vec![private_key],
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::from_millis(10)),
        ..Default::default()
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ssh");
    let addr = listener.local_addr().expect("ssh local addr");
    let (handle_tx, handle_rx) = oneshot::channel();
    let mut server = MockSshServer {
        behavior: MockSshServerBehavior {
            auth_mode,
            banner_chunks,
            handle_tx: Arc::new(Mutex::new(Some(handle_tx))),
        },
    };

    let task = tokio::spawn(async move {
        let _ = server.run_on_socket(cfg, &listener).await;
    });

    (addr, fingerprint, handle_rx, task)
}

async fn spawn_mock_ssh_server(
    seed: [u8; 32],
    auth_mode: SshAuthKind,
    banner_lines: Vec<String>,
) -> (
    SocketAddr,
    String,
    oneshot::Receiver<server::Handle>,
    tokio::task::JoinHandle<()>,
) {
    let chunks = banner_lines.into_iter().map(|s| (false, s)).collect();
    spawn_mock_ssh_server_chunks(seed, auth_mode, chunks).await
}

#[tokio::test]
async fn test_russh_client_none_and_keyboard_interactive_auth_and_host_key_pin() {
    // 1. `none` auth + exec + matching host key pin succeeds.
    {
        let (addr, fp, _handle_rx, server_task) = spawn_mock_ssh_server(
            [0x11; 32],
            SshAuthKind::None,
            vec![
                "{\"event\":\"info\",\"msg\":\"starting\"}\n".to_string(),
                "{\"event\":\"tunnel\",\"url\":\"https://loopback-ok.tunnl.gg\"}\n".to_string(),
            ],
        )
        .await;

        let mut profile = SshProviderProfile::tunnl_gg();
        profile.host = Cow::Owned("127.0.0.1".into());
        profile.port = addr.port();
        profile.pinned_host_key_sha256 = vec![Cow::Owned(fp)];

        let provider = RusshTunnelProvider::from_profile(profile);
        let session = provider
            .connect(Arc::new(NoopOrigin), SshTunnelConfig::default())
            .await
            .expect("none auth + matching pin must succeed");
        assert_eq!(session.provider(), TunnelProvider::TunnlGg);
        assert_eq!(session.public_hostname(), "loopback-ok.tunnl.gg");
        assert_eq!(session.public_url(), "https://loopback-ok.tunnl.gg:443");
        session.shutdown().await;
        server_task.abort();
    }

    // 2. `keyboard-interactive` RFC 4256 multi-prompt auth + shell + ANSI box banner succeeds.
    {
        let (addr, fp, _handle_rx, server_task) = spawn_mock_ssh_server(
            [0x22; 32],
            SshAuthKind::KeyboardInteractiveEmpty,
            vec![
                "│ Inspector: https://kbd-ok.tunl.online/inspect/999 │\n".to_string(),
                "│ Public: \x1b[32mhttps://kbd-ok.tunl.online\x1b[0m │\n".to_string(),
            ],
        )
        .await;

        let mut profile = SshProviderProfile::tunl_online();
        profile.host = Cow::Owned("127.0.0.1".into());
        profile.port = addr.port();
        profile.pinned_host_key_sha256 = vec![Cow::Owned(fp)];

        let provider = RusshTunnelProvider::from_profile(profile);
        let session = provider
            .connect(Arc::new(NoopOrigin), SshTunnelConfig::default())
            .await
            .expect("keyboard-interactive auth + matching pin must succeed");
        assert_eq!(session.provider(), TunnelProvider::TunlOnline);
        assert_eq!(session.public_hostname(), "kbd-ok.tunl.online");
        assert_eq!(session.public_url(), "https://kbd-ok.tunl.online:443");
        session.shutdown().await;
        server_task.abort();
    }

    // 3. Mismatched host key pin fails cleanly with `TunnelError::SshHostKeyMismatch`.
    {
        let (addr, actual_fp, _handle_rx, server_task) = spawn_mock_ssh_server(
            [0x33; 32],
            SshAuthKind::None,
            vec!["{\"event\":\"tunnel\",\"url\":\"https://mitm.tunnl.gg\"}\n".to_string()],
        )
        .await;

        let mut profile = SshProviderProfile::tunnl_gg();
        profile.host = Cow::Owned("127.0.0.1".into());
        profile.port = addr.port();
        profile.pinned_host_key_sha256 = vec![Cow::Borrowed("SHA256:WRONG_PIN_VALUE")];

        let provider = RusshTunnelProvider::from_profile(profile);
        let err = match provider
            .connect(Arc::new(NoopOrigin), SshTunnelConfig::default())
            .await
        {
            Ok(_) => panic!("mismatched host key must be rejected"),
            Err(err) => err,
        };
        match err {
            TunnelError::SshHostKeyMismatch {
                provider,
                fingerprint,
            } => {
                assert_eq!(provider, "tunnl.gg");
                assert_eq!(fingerprint, actual_fp);
            }
            other => panic!("expected SshHostKeyMismatch, got {other:?}"),
        }
        server_task.abort();
    }
}

struct EchoStreamOrigin {
    stream_calls: Arc<AtomicUsize>,
    seen_hostnames: Arc<Mutex<Vec<String>>>,
}

impl TunnelOrigin for EchoStreamOrigin {
    fn handle_http(
        &self,
        _req: TunnelHttpRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelHttpResponse> + Send>> {
        Box::pin(async { TunnelHttpResponse::new(StatusCode::OK, HeaderMap::new(), Bytes::new()) })
    }

    fn handle_websocket(
        &self,
        _req: TunnelWsRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelWsDecision> + Send>> {
        Box::pin(async {
            TunnelWsDecision::Reject(TunnelHttpResponse::new(
                StatusCode::FORBIDDEN,
                HeaderMap::new(),
                Bytes::new(),
            ))
        })
    }

    fn serve_http1_stream(
        &self,
        public_hostname: String,
        mut stream: TunnelIoStream,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.stream_calls.fetch_add(1, Ordering::SeqCst);
        self.seen_hostnames.lock().unwrap().push(public_hostname);
        Box::pin(async move {
            let mut buf = [0u8; 64];
            if let Ok(n) = stream.read(&mut buf).await
                && n > 0
            {
                let _ = stream.write_all(&buf[..n]).await;
                let _ = stream.flush().await;
            }
        })
    }
}

/// Review Focus #1: Standby SSH tunnel must reject inbound `forwarded-tcpip` channels
/// with `AdministrativelyProhibited` without killing the session or invoking `TunnelOrigin`,
/// and accept + serve channels once `activate()` is called.
#[tokio::test]
async fn test_standby_rejects_forwarded_channels_without_killing_session() {
    let (addr, fp, handle_rx, server_task) = spawn_mock_ssh_server(
        [0x44; 32],
        SshAuthKind::None,
        vec!["{\"event\":\"tunnel\",\"url\":\"https://standby-check.tunnl.gg\"}\n".to_string()],
    )
    .await;

    let mut profile = SshProviderProfile::tunnl_gg();
    profile.host = Cow::Owned("127.0.0.1".into());
    profile.port = addr.port();
    profile.pinned_host_key_sha256 = vec![Cow::Owned(fp)];

    let stream_calls = Arc::new(AtomicUsize::new(0));
    let seen_hostnames = Arc::new(Mutex::new(Vec::new()));
    let origin = Arc::new(EchoStreamOrigin {
        stream_calls: Arc::clone(&stream_calls),
        seen_hostnames: Arc::clone(&seen_hostnames),
    });

    let provider = RusshTunnelProvider::from_profile(profile);
    let session = provider
        .connect(origin, SshTunnelConfig::default())
        .await
        .expect("connect in standby");
    let server_handle = handle_rx.await.expect("server handle");

    // 1. Before activate(): forwarded-tcpip MUST be rejected cleanly!
    let rejected = server_handle
        .channel_open_forwarded_tcpip("", 80, "127.0.0.1", 50000)
        .await;
    assert!(
        matches!(
            rejected,
            Err(russh::Error::ChannelOpenFailure(
                ChannelOpenFailure::AdministrativelyProhibited
            ))
        ),
        "standby must reject with AdministrativelyProhibited, got {rejected:?}"
    );
    assert_eq!(stream_calls.load(Ordering::SeqCst), 0);

    // Confirm session is still alive after rejection!
    assert!(
        tokio::time::timeout(Duration::from_millis(40), session.wait_closed())
            .await
            .is_err(),
        "rejecting standby forwarded channel must NOT kill the SSH session"
    );

    // 2. Call activate(): next forwarded-tcpip MUST be accepted and echo data!
    session.activate();
    let channel = server_handle
        .channel_open_forwarded_tcpip("", 80, "127.0.0.1", 50001)
        .await
        .expect("post-activate forwarded channel must be accepted");
    let mut stream = channel.into_stream();
    stream.write_all(b"hello-over-ssh").await.unwrap();
    stream.flush().await.unwrap();
    let mut reply = [0u8; 14];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"hello-over-ssh");
    assert_eq!(stream_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        seen_hostnames.lock().unwrap().as_slice(),
        &["standby-check.tunnl.gg".to_string()]
    );

    session.shutdown().await;
    server_task.abort();
}

/// Review Focus #3: Blackholed SSH endpoints (both silent TCP accept AND SSH-id sent then
/// stalled mid-KEX) must fail within `attempt_timeout` AND immediately close the TCP socket
/// so `russh`'s spawned `session.run` never leaks.
#[tokio::test]
async fn test_blackholed_ssh_handshake_times_out_within_attempt_timeout() {
    // Sub-case A: accepts TCP and never writes a single byte.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer_closed_tx, peer_closed_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            loop {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        let _ = peer_closed_tx.send(());
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });

        let mut profile = SshProviderProfile::tunnl_gg();
        profile.host = Cow::Owned("127.0.0.1".into());
        profile.port = addr.port();
        let cfg = SshTunnelConfig {
            attempt_timeout: Duration::from_millis(120),
            ..Default::default()
        };
        let started = tokio::time::Instant::now();
        let res = RusshTunnelProvider::from_profile(profile)
            .connect(Arc::new(NoopOrigin), cfg)
            .await;
        assert!(matches!(res, Err(TunnelError::SshTimeout)));
        assert!(started.elapsed() < Duration::from_secs(1));
        tokio::time::timeout(Duration::from_millis(500), peer_closed_rx)
            .await
            .expect("peer must observe TCP EOF immediately on timeout")
            .unwrap();
    }

    // Sub-case B: sends SSH identification string then stalls mid-KEX.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer_closed_tx, peer_closed_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.write_all(b"SSH-2.0-MockKexStall\r\n").await;
            let _ = sock.flush().await;
            // Read until EOF/close without ever sending KEXINIT.
            let mut buf = [0u8; 1024];
            loop {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        let _ = peer_closed_tx.send(());
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });

        let mut profile = SshProviderProfile::tunnl_gg();
        profile.host = Cow::Owned("127.0.0.1".into());
        profile.port = addr.port();
        let cfg = SshTunnelConfig {
            attempt_timeout: Duration::from_millis(120),
            ..Default::default()
        };
        let started = tokio::time::Instant::now();
        let res = RusshTunnelProvider::from_profile(profile)
            .connect(Arc::new(NoopOrigin), cfg)
            .await;
        assert!(matches!(res, Err(TunnelError::SshTimeout)));
        assert!(started.elapsed() < Duration::from_secs(1));
        tokio::time::timeout(Duration::from_millis(500), peer_closed_rx)
            .await
            .expect("mid-KEX peer must observe TCP close immediately on timeout")
            .unwrap();
    }
}

struct UpgradingOrigin {
    upgraded_tx: Mutex<Option<mpsc::UnboundedSender<()>>>,
}

impl TunnelOrigin for UpgradingOrigin {
    fn handle_http(
        &self,
        _req: TunnelHttpRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelHttpResponse> + Send>> {
        Box::pin(async { TunnelHttpResponse::new(StatusCode::OK, HeaderMap::new(), Bytes::new()) })
    }

    fn handle_websocket(
        &self,
        _req: TunnelWsRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelWsDecision> + Send>> {
        Box::pin(async {
            TunnelWsDecision::Reject(TunnelHttpResponse::new(
                StatusCode::FORBIDDEN,
                HeaderMap::new(),
                Bytes::new(),
            ))
        })
    }

    fn serve_http1_stream(
        &self,
        _public_hostname: String,
        mut stream: TunnelIoStream,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let tx = self.upgraded_tx.lock().unwrap().clone();
        Box::pin(async move {
            // Read an HTTP/1.1 upgrade request line, send 101 Switching Protocols, then echo
            // upgraded duplex bytes until peer closes (holding PermittedStream alive!).
            let mut req_buf = [0u8; 256];
            if stream.read(&mut req_buf).await.unwrap_or(0) == 0 {
                return;
            }
            let _ = stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")
                .await;
            let _ = stream.flush().await;
            if let Some(tx) = tx {
                let _ = tx.send(());
            }
            let mut buf = [0u8; 64];
            while let Ok(n) = stream.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if stream.write_all(&buf[..n]).await.is_err() {
                    break;
                }
                let _ = stream.flush().await;
            }
        })
    }
}

/// Review Focus #2: Upgraded WebSocket stream over SSH tunnel must retain its
/// `MAX_CONCURRENT_STREAMS` semaphore permit across HTTP `101` until the stream closes.
#[tokio::test]
async fn test_websocket_upgrade_retains_stream_permit_until_close() {
    let (addr, fp, handle_rx, server_task) = spawn_mock_ssh_server(
        [0x55; 32],
        SshAuthKind::None,
        vec!["{\"event\":\"tunnel\",\"url\":\"https://ws-permit.tunnl.gg\"}\n".to_string()],
    )
    .await;

    let mut profile = SshProviderProfile::tunnl_gg();
    profile.host = Cow::Owned("127.0.0.1".into());
    profile.port = addr.port();
    profile.pinned_host_key_sha256 = vec![Cow::Owned(fp)];

    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_STREAMS));
    let (upgraded_tx, mut upgraded_rx) = mpsc::unbounded_channel();
    let origin = Arc::new(UpgradingOrigin {
        upgraded_tx: Mutex::new(Some(upgraded_tx)),
    });

    let provider = RusshTunnelProvider::from_profile(profile).with_semaphore(Arc::clone(&sem));
    let session = provider
        .connect(origin, SshTunnelConfig::default())
        .await
        .expect("connect");
    session.activate();
    let server_handle = handle_rx.await.expect("server handle");

    assert_eq!(sem.available_permits(), MAX_CONCURRENT_STREAMS);

    let channel = server_handle
        .channel_open_forwarded_tcpip("", 80, "127.0.0.1", 50002)
        .await
        .expect("open forwarded channel");
    let mut stream = channel.into_stream();
    stream
        .write_all(b"GET /ws HTTP/1.1\r\nHost: ws-permit.tunnl.gg\r\nUpgrade: websocket\r\n\r\n")
        .await
        .unwrap();
    stream.flush().await.unwrap();

    tokio::time::timeout(Duration::from_secs(2), upgraded_rx.recv())
        .await
        .expect("upgrade completed")
        .unwrap();

    let mut resp = [0u8; 80];
    let n = stream.read(&mut resp).await.unwrap();
    assert!(
        std::str::from_utf8(&resp[..n])
            .unwrap()
            .starts_with("HTTP/1.1 101")
    );

    // Permit MUST stay decremented while upgraded duplex stream stays open!
    assert_eq!(sem.available_permits(), MAX_CONCURRENT_STREAMS - 1);

    // Send a payload over the upgraded stream and confirm permit is still held.
    stream.write_all(b"ws-frame").await.unwrap();
    stream.flush().await.unwrap();
    let mut echo = [0u8; 8];
    stream.read_exact(&mut echo).await.unwrap();
    assert_eq!(&echo, b"ws-frame");
    assert_eq!(sem.available_permits(), MAX_CONCURRENT_STREAMS - 1);

    // Closing the upgraded stream must release the permit back to MAX_CONCURRENT_STREAMS!
    drop(stream);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while sem.available_permits() != MAX_CONCURRENT_STREAMS {
        assert!(
            tokio::time::Instant::now() < deadline,
            "permit was not released after upgraded stream close (available={})",
            sem.available_permits()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    session.shutdown().await;
    server_task.abort();
}

/// Regression: when standby SSH closes in the exact same turn that Cloudflare returns HTTP 429
/// with `Retry-After`, BOTH `standby_closed_fut` and `cf_task` are ready simultaneously in
/// `race_four_way`'s `biased` select. The race must NOT promote the dead standby session and
/// must honor the `Retry-After` cycle backoff.
#[tokio::test]
async fn test_simultaneous_standby_close_and_cf_429_preserves_retry_after() {
    type ClosedRx = watch::Receiver<Option<Result<(), String>>>;

    struct SyncCloseSession {
        hostname: String,
        closed_rx: ClosedRx,
        wait_registered: Mutex<Option<oneshot::Sender<()>>>,
    }

    impl SshTunnelSession for SyncCloseSession {
        fn provider(&self) -> TunnelProvider {
            TunnelProvider::TunnlGg
        }
        fn public_hostname(&self) -> &str {
            &self.hostname
        }
        fn public_url(&self) -> String {
            format!("https://{}:443", self.hostname)
        }
        fn initial_rtt_ms(&self) -> Option<u32> {
            Some(5)
        }
        fn activate(&self) {}
        fn wait_closed(&self) -> Pin<Box<dyn Future<Output = Result<(), TunnelError>> + Send>> {
            if let Some(tx) = self.wait_registered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let mut rx = self.closed_rx.clone();
            Box::pin(async move {
                loop {
                    if let Some(res) = rx.borrow().clone() {
                        return res.map_err(TunnelError::SshClosed);
                    }
                    if rx.changed().await.is_err() {
                        return Err(TunnelError::SshClosed("channel dropped".into()));
                    }
                }
            })
        }
        fn shutdown(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(async {})
        }
    }

    struct SyncCloseProvider {
        attempt: AtomicUsize,
        closed_rx: Mutex<Option<ClosedRx>>,
        wait_registered: Mutex<Option<oneshot::Sender<()>>>,
    }

    impl SshTunnelProvider for SyncCloseProvider {
        fn provider(&self) -> TunnelProvider {
            TunnelProvider::TunnlGg
        }
        fn connect(
            &self,
            _origin: Arc<dyn TunnelOrigin>,
            _config: SshTunnelConfig,
        ) -> Pin<Box<dyn Future<Output = Result<Box<dyn SshTunnelSession>, TunnelError>> + Send>>
        {
            let idx = self.attempt.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                let closed_rx = self.closed_rx.lock().unwrap().take().unwrap();
                let wait_registered = self.wait_registered.lock().unwrap().take();
                Box::pin(async move {
                    Ok(Box::new(SyncCloseSession {
                        hostname: "dead-standby.tunnl.gg".into(),
                        closed_rx,
                        wait_registered: Mutex::new(wait_registered),
                    }) as Box<dyn SshTunnelSession>)
                })
            } else {
                let (tx, rx) = watch::channel(None);
                tokio::spawn(async move {
                    tx.closed().await;
                });
                Box::pin(async move {
                    Ok(Box::new(SyncCloseSession {
                        hostname: "recovered-after-429.tunnl.gg".into(),
                        closed_rx: rx,
                        wait_registered: Mutex::new(None),
                    }) as Box<dyn SshTunnelSession>)
                })
            }
        }
    }

    let (closed_tx, closed_rx) = watch::channel(None);
    let (wait_reg_tx, wait_reg_rx) = oneshot::channel::<()>();
    let closed_tx = Arc::new(Mutex::new(Some(closed_tx)));
    let wait_reg_rx = Arc::new(Mutex::new(Some(wait_reg_rx)));

    let provision_calls = Arc::new(AtomicUsize::new(0));
    let mut timings = race_timings();
    timings.cloudflare_preference_window = Duration::from_millis(300);
    timings.provision_backoff_base = Duration::from_millis(10);

    let backend = Arc::new(RaceBackend {
        provision_fn: Box::new(move |idx| {
            if idx == 0 {
                let closed_tx = Arc::clone(&closed_tx);
                let wait_reg_rx = Arc::clone(&wait_reg_rx);
                Box::pin(async move {
                    // Wait until standby SSH has registered `wait_closed()` inside `race_four_way`,
                    // yield so `race_four_way` enters `tokio::select!`, then mark standby closed
                    // and return HTTP 429 in the exact same task poll with zero `.await` between.
                    let rx = wait_reg_rx.lock().unwrap().take();
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    tokio::task::yield_now().await;
                    let tx = closed_tx.lock().unwrap().take();
                    if let Some(tx) = tx {
                        let _ = tx.send(Some(Err("simultaneous standby close".into())));
                    }
                    Err(TunnelError::ProvisionHttpStatus {
                        status: 429,
                        message: "rate limited".into(),
                        retry_after: Some(Duration::from_millis(220)),
                        fatal: false,
                    })
                })
            } else {
                Box::pin(async { Err(TunnelError::ProvisionNetwork("still down".into())) })
            }
        }),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![],
        cert_pem: None,
        timings,
        ssh_providers: vec![Arc::new(SyncCloseProvider {
            attempt: AtomicUsize::new(0),
            closed_rx: Mutex::new(Some(closed_rx)),
            wait_registered: Mutex::new(Some(wait_reg_tx)),
        })],
    });

    let collector = EventCollector::new();
    let started = tokio::time::Instant::now();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let _connected = collector
        .wait_for_state(Duration::from_secs(2), |s| {
            matches!(
                s,
                RemoteTunnelState::Connected { public_url, .. }
                if public_url == "https://recovered-after-429.tunnl.gg:443"
            )
        })
        .await;
    let elapsed = started.elapsed();
    let states = collector.states();

    assert!(
        !states.iter().any(|s| matches!(
            s,
            RemoteTunnelState::Connected { public_url, .. }
            if public_url == "https://dead-standby.tunnl.gg:443"
        )),
        "dead standby session must never be published as Connected: {states:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(200),
        "cycle retry must honor Cloudflare 220ms Retry-After, elapsed={elapsed:?}"
    );
    handle.shutdown().await;
}

/// Regression: fragmented stdout JSON interrupted by an interleaved stderr line must not
/// corrupt the stdout line buffer during URL discovery.
#[tokio::test]
async fn test_discover_public_hostname_isolates_fragmented_stdout_from_stderr() {
    let (addr, fp, _handle_rx, server_task) = spawn_mock_ssh_server_chunks(
        [0x66; 32],
        SshAuthKind::None,
        vec![
            (false, "{\"event\":\"tunnel\",".to_string()),
            (true, "stderr diagnostic warning\n".to_string()),
            (
                false,
                "\"url\":\"https://split-ok.tunnl.gg\"}\n".to_string(),
            ),
        ],
    )
    .await;

    let mut profile = SshProviderProfile::tunnl_gg();
    profile.host = Cow::Owned("127.0.0.1".into());
    profile.port = addr.port();
    profile.pinned_host_key_sha256 = vec![Cow::Owned(fp)];

    let session = RusshTunnelProvider::from_profile(profile)
        .connect(Arc::new(NoopOrigin), SshTunnelConfig::default())
        .await
        .expect("fragmented stdout with interleaved stderr must still parse URL");
    assert_eq!(session.public_url(), "https://split-ok.tunnl.gg:443");
    session.shutdown().await;
    server_task.abort();
}

type DnsProbeFn = Arc<dyn Fn(&str, usize) -> Result<bool, TunnelError> + Send + Sync>;

struct DnsProbeRaceBackend {
    inner: RaceBackend,
    dns_probe: DnsProbeFn,
}

impl TunnelBackend for DnsProbeRaceBackend {
    fn provision(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<QuickTunnelCredentials, TunnelError>> + Send>> {
        self.inner.provision()
    }

    fn discover_edge_addrs(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, TunnelError>> + Send>> {
        self.inner.discover_edge_addrs()
    }

    fn ssh_providers(&self) -> Vec<Arc<dyn SshTunnelProvider>> {
        self.inner.ssh_providers()
    }

    fn extra_root_certs_pem(&self) -> Option<Vec<u8>> {
        self.inner.extra_root_certs_pem()
    }

    fn timings(&self) -> SupervisorTimings {
        self.inner.timings()
    }

    fn verify_public_dns_enabled(&self) -> bool {
        true
    }

    fn probe_public_hostname_dns(
        &self,
        hostname: &str,
        attempt: usize,
    ) -> Pin<Box<dyn Future<Output = Result<bool, TunnelError>> + Send>> {
        let res = (self.dns_probe)(hostname, attempt);
        Box::pin(async move { res })
    }
}

/// Regression: when Cloudflare `registerConnection` succeeds but the assigned
/// `*.trycloudflare.com` hostname remains `NXDOMAIN`, the supervisor must NOT advertise
/// the dead Cloudflare URL and must automatically promote the ready SSH fallback tunnel.
#[tokio::test]
async fn test_race_cloudflare_nxdomain_falls_back_to_ssh() {
    let cert = generate_mock_edge_cert();
    let (ep, edge_addr) = bind_mock_edge_endpoint(cert.server_config);
    let edge_task = tokio::spawn(async move {
        let conn = ep.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![9; 16],
                location_name: "SIN".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn.closed().await;
    });

    let ssh_stats = MockSshStats::new();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let probe_calls_ref = Arc::clone(&probe_calls);
    let backend = Arc::new(DnsProbeRaceBackend {
        inner: RaceBackend {
            provision_fn: Box::new(|_| {
                Box::pin(async { Ok(sample_creds("dead-nxdomain.trycloudflare.com", 9)) })
            }),
            provision_calls: Arc::new(AtomicUsize::new(0)),
            edge_addrs: vec![edge_addr],
            cert_pem: Some(cert.cert_pem),
            timings: race_timings(),
            ssh_providers: vec![MockSshProvider::new(
                TunnelProvider::TunnlGg,
                Arc::clone(&ssh_stats),
                |_| MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(20),
                    hostname: "fallback-ok.tunnl.gg".to_string(),
                    close_after: None,
                },
            )],
        },
        dns_probe: Arc::new(move |host, _attempt| {
            assert_eq!(host, "dead-nxdomain.trycloudflare.com");
            probe_calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(false) // simulate persistent NXDOMAIN
        }),
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::TunnlGg),
            ref public_url,
            ..
        } if public_url == "https://fallback-ok.tunnl.gg:443"
    ));

    let states = collector.states();
    assert!(
        !states.iter().any(|s| matches!(
            s,
            RemoteTunnelState::Connected { public_url, .. }
            if public_url.contains("dead-nxdomain.trycloudflare.com")
        )),
        "NXDOMAIN Cloudflare URL must never be advertised as Connected: {states:?}"
    );
    assert!(
        probe_calls.load(Ordering::SeqCst) >= 1,
        "DNS readiness probe must have been invoked"
    );
    assert!(ssh_stats.activated.load(Ordering::SeqCst));

    handle.shutdown().await;
    edge_task.abort();
}

/// Regression: when Cloudflare `*.trycloudflare.com` DNS propagates on the second poll
/// (after an initial NXDOMAIN), Cloudflare still wins the race and aborts SSH standby.
#[tokio::test]
async fn test_race_cloudflare_dns_propagates_on_second_probe_wins_over_ssh() {
    let cert = generate_mock_edge_cert();
    let (ep, edge_addr) = bind_mock_edge_endpoint(cert.server_config);
    let edge_task = tokio::spawn(async move {
        let conn = ep.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![10; 16],
                location_name: "NRT".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn.closed().await;
    });

    let ssh_stats = MockSshStats::new();
    let backend = Arc::new(DnsProbeRaceBackend {
        inner: RaceBackend {
            provision_fn: Box::new(|_| {
                Box::pin(async { Ok(sample_creds("ready-second-try.trycloudflare.com", 10)) })
            }),
            provision_calls: Arc::new(AtomicUsize::new(0)),
            edge_addrs: vec![edge_addr],
            cert_pem: Some(cert.cert_pem),
            timings: race_timings(),
            ssh_providers: vec![MockSshProvider::new(
                TunnelProvider::TunnlGg,
                Arc::clone(&ssh_stats),
                |_| MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(5),
                    hostname: "standby-unused.tunnl.gg".to_string(),
                    close_after: None,
                },
            )],
        },
        dns_probe: Arc::new(|host, attempt| {
            assert_eq!(host, "ready-second-try.trycloudflare.com");
            Ok(attempt >= 1)
        }),
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            ref public_url,
            ..
        } if public_url == "https://ready-second-try.trycloudflare.com:443"
    ));
    assert!(!ssh_stats.activated.load(Ordering::SeqCst));

    handle.shutdown().await;
    edge_task.abort();
}

/// When Cloudflare fails and `tunnl.gg` finishes faster than `tunl.online`, the supervisor
/// parks `tunnl.gg` as a last-resort standby and promotes the browser-direct `tunl.online`
/// tunnel once it connects (shutting down `tunnl.gg`).
#[tokio::test]
async fn test_race_prefers_browser_direct_ssh_over_faster_tunnl_gg() {
    let s_tunnl = MockSshStats::new();
    let s_online = MockSshStats::new();
    let s_lhr = MockSshStats::new();

    let backend = Arc::new(RaceBackend {
        provision_fn: Box::new(|_| {
            Box::pin(async { Err(TunnelError::ProvisionNetwork("cf down".into())) })
        }),
        provision_calls: Arc::new(AtomicUsize::new(0)),
        edge_addrs: vec![],
        cert_pem: None,
        timings: race_timings(),
        ssh_providers: vec![
            MockSshProvider::new(TunnelProvider::TunnlGg, Arc::clone(&s_tunnl), |_| {
                MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(10),
                    hostname: "fast-interstitial.tunnl.gg".into(),
                    close_after: None,
                }
            }),
            MockSshProvider::new(TunnelProvider::TunlOnline, Arc::clone(&s_online), |_| {
                MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(55),
                    hostname: "browser-ok.tunl.online".into(),
                    close_after: None,
                }
            }),
            MockSshProvider::new(TunnelProvider::LocalhostRun, Arc::clone(&s_lhr), |_| {
                MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(250),
                    hostname: "slower.lhr.life".into(),
                    close_after: None,
                }
            }),
        ],
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(2), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::TunlOnline),
            ref public_url,
            ..
        } if public_url == "https://browser-ok.tunl.online:443"
    ));
    assert!(!s_tunnl.activated.load(Ordering::SeqCst));
    assert!(s_online.activated.load(Ordering::SeqCst));
    assert!(!s_lhr.activated.load(Ordering::SeqCst));

    handle.shutdown().await;
}

/// When Cloudflare and all browser-direct SSH providers (`tunl.online`, `localhost.run`) fail,
/// the already-connected `tunnl.gg` standby is promoted immediately as last-resort fallback.
#[tokio::test]
async fn test_race_falls_back_to_tunnl_gg_when_preferred_ssh_fail() {
    let s_tunnl = MockSshStats::new();
    let s_online = MockSshStats::new();
    let s_lhr = MockSshStats::new();

    let backend = Arc::new(RaceBackend {
        provision_fn: Box::new(|_| {
            Box::pin(async { Err(TunnelError::ProvisionNetwork("cf down".into())) })
        }),
        provision_calls: Arc::new(AtomicUsize::new(0)),
        edge_addrs: vec![],
        cert_pem: None,
        timings: race_timings(),
        ssh_providers: vec![
            MockSshProvider::new(TunnelProvider::TunnlGg, Arc::clone(&s_tunnl), |_| {
                MockSshBehavior::SucceedAfter {
                    delay: Duration::from_millis(10),
                    hostname: "last-resort.tunnl.gg".into(),
                    close_after: None,
                }
            }),
            MockSshProvider::new(TunnelProvider::TunlOnline, Arc::clone(&s_online), |_| {
                MockSshBehavior::FailAfter {
                    delay: Duration::from_millis(35),
                    msg: "tunl.online down".into(),
                }
            }),
            MockSshProvider::new(TunnelProvider::LocalhostRun, Arc::clone(&s_lhr), |_| {
                MockSshBehavior::FailAfter {
                    delay: Duration::from_millis(45),
                    msg: "localhost.run down".into(),
                }
            }),
        ],
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(NoopOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(2), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::TunnlGg),
            ref public_url,
            ..
        } if public_url == "https://last-resort.tunnl.gg:443"
    ));
    assert!(s_tunnl.activated.load(Ordering::SeqCst));

    handle.shutdown().await;
}

// ============================================================================
// 4. Optional Live 3-Provider SSH Smoke Test
// ============================================================================

/// Live smoke test connecting all 3 production SSH fallback providers (`tunnl.gg`,
/// `tunl.online`, `localhost.run`) with pinned ED25519 keys, verifying auth,
/// `tcpip_forward("", 80)`, and valid `:443` URL extraction.
///
/// Run manually with:
/// `cargo test -p dorat-tunnel --test ssh_tunnel_tests test_live_ssh_providers_smoke -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn test_live_ssh_providers_smoke() {
    let providers = default_ssh_providers();
    assert_eq!(providers.len(), 3);

    for provider in providers {
        let kind = provider.provider();
        let session = provider
            .connect(Arc::new(NoopOrigin), SshTunnelConfig::default())
            .await
            .unwrap_or_else(|e| panic!("live SSH provider {} failed: {e}", kind.display_name()));
        let url = session.public_url();
        eprintln!(
            "LIVE SSH {} connected: {} (rtt={:?}ms)",
            kind.display_name(),
            url,
            session.initial_rtt_ms()
        );
        assert!(
            url.starts_with("https://") && url.ends_with(":443"),
            "expected https://<host>:443, got {url}"
        );
        session.shutdown().await;
    }
}
