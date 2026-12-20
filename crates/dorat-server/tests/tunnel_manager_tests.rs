use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use dorat_core::config::{RemoteConfig, load_config_lenient};
use dorat_core::protocol::{
    ClientControl, ClientKind, MAX_TUNNEL_LOG_ENTRIES, PROTOCOL_VERSION, RemoteTunnelState,
    ServerControl, TunnelLogEntry, TunnelLogLevel, TunnelProvider, TunnelStage, WireFrame,
    decode_frame, try_encode_frame,
};
use dorat_core::security::{
    AuthResult, PER_IP_MAX_FAILS, REMOTE_PASSWORD_GENERATED_LEN, REMOTE_PASSWORD_HEADER,
    validate_password_strength,
};
use dorat_server::{
    ClientOutbound, ServerManager, ServerOpts, ServerTunnelOrigin, TunnelSpawner,
};
use dorat_tunnel::{
    QuickTunnelCredentials, TunnelBackend, TunnelError, TunnelEvent, TunnelOrigin,
    spawn_quick_tunnel_with_backend,
};
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Message, Role};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let mut rnd = [0u8; 6];
        let _ = getrandom::fill(&mut rnd);
        let name = format!(
            "dorat-tunnel-mgr-{label}-{}-{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            rnd[0],
            rnd[1],
            rnd[2],
            rnd[3]
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn opts(&self, enable_remote_http: bool, enable_cloudflare_tunnel: bool) -> ServerOpts {
        ServerOpts {
            config_path: self.path.join("config.toml"),
            state_dir: self.path.join("state"),
            history_dir: self.path.join("history"),
            attachment_dir: Some(self.path.join("paste")),
            install_signal_handlers: false,
            watch_config: false,
            enable_remote_http,
            enable_cloudflare_tunnel,
            ..ServerOpts::default()
        }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        // Restore write permissions on config.toml if a test marked it read-only.
        let cfg = self.path.join("config.toml");
        if cfg.exists() {
            set_readonly(&cfg, false);
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn set_readonly(path: &Path, readonly: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if readonly { 0o444 } else { 0o600 };
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = std::fs::metadata(path) {
            let mut perms = meta.permissions();
            perms.set_readonly(readonly);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

fn drain_controls(out: &mut ClientOutbound) -> Vec<ServerControl> {
    let mut ctrls = Vec::new();
    while let Some(frame) = out.try_next_frame() {
        if let Ok(Some(ctrl)) = frame.parse_server_control() {
            ctrls.push(ctrl);
        }
    }
    ctrls
}

async fn complete_hello(
    mgr: &Arc<ServerManager>,
    client_id: u64,
    kind: ClientKind,
    out: &mut ClientOutbound,
) {
    mgr.process_client_control(
        client_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: kind,
            vt_build_id: Some("test-vt".to_string()),
            supports_snapshot: false,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .expect("process Hello");
    let _ = drain_controls(out);
}

/// 100% offline `TunnelBackend` whose `provision()` parks until `QuickTunnelHandle::shutdown()`
/// cancels the supervisor loop. Its `Drop` runs strictly when the supervisor task exits and
/// drops `SupervisorContext`, deterministically proving `handle.shutdown().await` completed.
struct MockHoldingBackend {
    shutdown_count: Arc<AtomicUsize>,
}

impl Drop for MockHoldingBackend {
    fn drop(&mut self) {
        self.shutdown_count.fetch_add(1, Ordering::AcqRel);
    }
}

impl TunnelBackend for MockHoldingBackend {
    fn provision(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<QuickTunnelCredentials, TunnelError>> + Send>> {
        Box::pin(std::future::pending::<
            Result<QuickTunnelCredentials, TunnelError>,
        >())
    }

    fn discover_edge_addrs(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, TunnelError>> + Send>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

fn allocate_free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("allocate free loopback port");
    listener.local_addr().expect("listener local_addr").port()
}

fn make_mock_spawner() -> (TunnelSpawner, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let spawn_count = Arc::new(AtomicUsize::new(0));
    let shutdown_count = Arc::new(AtomicUsize::new(0));
    let sp_clone = Arc::clone(&spawn_count);
    let sd_clone = Arc::clone(&shutdown_count);
    let spawner: TunnelSpawner = Arc::new(move |origin, on_event| {
        sp_clone.fetch_add(1, Ordering::AcqRel);
        let backend = Arc::new(MockHoldingBackend {
            shutdown_count: Arc::clone(&sd_clone),
        });
        spawn_quick_tunnel_with_backend(origin, backend, on_event)
    });
    (spawner, spawn_count, shutdown_count)
}

#[tokio::test]
async fn test_remote_client_cannot_see_tunnel_status_or_retry() {
    let dir = TempDirGuard::new("remote-isolation");
    let mgr = ServerManager::new(dir.opts(false, false)).expect("ServerManager::new");

    // Bind local HTTP listener on ephemeral port so `remote_listen_addr` is populated.
    let cfg = RemoteConfig {
        enabled: true,
        password: "strong-isolation-password-1234".to_string(),
        port: 0,
        ..RemoteConfig::default()
    };
    mgr.rebind_remote_http(&cfg).await;
    let real_listen_addr = mgr
        .status_snapshot()
        .remote_listen_addr
        .expect("local HTTP listen addr populated");

    // Register one local client and one remote client, completing Hello and draining initial frames.
    let (local_id, mut local_out) = mgr.register_client(true, None);
    let (remote_id, mut remote_out) = mgr.register_client(false, Some("sess-remote-1".to_string()));
    complete_hello(&mgr, local_id, ClientKind::LocalDesktop, &mut local_out).await;
    complete_hello(&mgr, remote_id, ClientKind::Web, &mut remote_out).await;

    // Inject simulated Connected tunnel state + log entry.
    let connected_state = RemoteTunnelState::Connected {
        provider: Some(TunnelProvider::Cloudflare),
        public_url: "https://x.trycloudflare.com".to_string(),
        edge_colo: Some("SJC".to_string()),
        rtt_ms: Some(25),
    };
    mgr.apply_tunnel_event(TunnelEvent::StateChanged(connected_state.clone()));
    mgr.apply_tunnel_event(TunnelEvent::Log(TunnelLogEntry {
        timestamp_secs: 1_700_000_000,
        level: TunnelLogLevel::Info,
        message: "Connected via SJC (RTT 25 ms)".to_string(),
    }));

    // Local client MUST receive RemoteTunnelStatus broadcasts; remote client MUST receive NOTHING.
    let local_events = drain_controls(&mut local_out);
    assert!(
        local_events.iter().any(|c| matches!(
            c,
            ServerControl::RemoteTunnelStatus { state, logs }
                if state == &connected_state && !logs.is_empty()
        )),
        "local client must receive RemoteTunnelStatus broadcast; got {local_events:?}"
    );
    let remote_events = drain_controls(&mut remote_out);
    assert!(
        remote_events.is_empty(),
        "remote client MUST NOT receive RemoteTunnelStatus broadcasts; got {remote_events:?}"
    );

    // QueryServerStatus: local gets full metadata; remote gets scrubbed zero-leak fields.
    mgr.process_client_control(local_id, ClientControl::QueryServerStatus)
        .await
        .unwrap();
    mgr.process_client_control(remote_id, ClientControl::QueryServerStatus)
        .await
        .unwrap();

    let local_status = drain_controls(&mut local_out);
    assert!(
        local_status.iter().any(|c| matches!(
            c,
            ServerControl::ServerStatusReport {
                remote_listen_addr: Some(addr),
                remote_tunnel,
                remote_tunnel_logs,
                ..
            } if addr == &real_listen_addr
                && remote_tunnel == &connected_state
                && !remote_tunnel_logs.is_empty()
        )),
        "local QueryServerStatus must include listen addr, tunnel state, and logs; got {local_status:?}"
    );

    let remote_status = drain_controls(&mut remote_out);
    assert!(
        remote_status.iter().any(|c| matches!(
            c,
            ServerControl::ServerStatusReport {
                remote_listen_addr: None,
                remote_tunnel: RemoteTunnelState::Disabled,
                remote_tunnel_logs,
                ..
            } if remote_tunnel_logs.is_empty()
        )),
        "remote QueryServerStatus MUST scrub listen addr, tunnel state, and logs; got {remote_status:?}"
    );

    // Remote client sending RetryRemoteTunnel MUST get Error { code: "forbidden" }.
    mgr.process_client_control(remote_id, ClientControl::RetryRemoteTunnel)
        .await
        .unwrap();
    let retry_reply = drain_controls(&mut remote_out);
    assert!(
        retry_reply
            .iter()
            .any(|c| matches!(c, ServerControl::Error { code, .. } if code == "forbidden")),
        "remote RetryRemoteTunnel must return Error(forbidden); got {retry_reply:?}"
    );

    mgr.shutdown_async().await;
}

#[tokio::test]
async fn test_tunnel_log_ring_capped_at_40_and_sanitized() {
    let dir = TempDirGuard::new("log-ring");
    let mgr = ServerManager::new(dir.opts(false, false)).expect("ServerManager::new");

    for i in 0u64..50 {
        let noisy = format!(
            "entry-{i:02}\r\nsecond-line\t\x00\x1b[31m-{}",
            "é".repeat(250)
        );
        mgr.apply_tunnel_event(TunnelEvent::Log(TunnelLogEntry {
            timestamp_secs: 1_700_000_000 + i,
            level: TunnelLogLevel::Info,
            message: noisy,
        }));
    }

    let (_, logs) = mgr.remote_tunnel_snapshot();
    assert_eq!(
        logs.len(),
        MAX_TUNNEL_LOG_ENTRIES,
        "tunnel log ring must be strictly capped at 40 entries"
    );
    assert_eq!(logs[0].timestamp_secs, 1_700_000_010);
    assert!(logs[0].message.starts_with("entry-10 second-line"));
    assert_eq!(logs[39].timestamp_secs, 1_700_000_049);
    assert!(logs[39].message.starts_with("entry-49 second-line"));

    for entry in &logs {
        assert!(
            !entry.message.contains('\n') && !entry.message.contains('\r'),
            "sanitized log entry must not contain newlines: {:?}",
            entry.message
        );
        assert!(
            !entry.message.chars().any(char::is_control),
            "sanitized log entry must not contain control chars: {:?}",
            entry.message
        );
        assert!(
            entry.message.chars().count() <= 200,
            "sanitized log entry must be <= 200 chars, got {}",
            entry.message.chars().count()
        );
    }

    mgr.shutdown_async().await;
}

#[tokio::test]
async fn test_readonly_config_with_empty_password_fails_closed() {
    let dir = TempDirGuard::new("readonly-fail-closed");
    let opts = dir.opts(true, true);
    let port = allocate_free_port();
    std::fs::write(
        &opts.config_path,
        format!(
            "[remote]\nenabled = true\npassword = \"\"\nbind_addr = \"127.0.0.1\"\nport = {port}\n"
        ),
    )
    .expect("write initial config.toml");
    set_readonly(&opts.config_path, true);

    let (spawner, spawn_count, _shutdown_count) = make_mock_spawner();
    let mgr = ServerManager::new_with_tunnel_spawner(opts.clone(), spawner)
        .expect("ServerManager::new_with_tunnel_spawner");

    let (local_id, mut local_out) = mgr.register_client(true, None);
    let (remote_id, mut remote_out) = mgr.register_client(false, Some("sess-1".to_string()));
    complete_hello(&mgr, local_id, ClientKind::LocalDesktop, &mut local_out).await;
    complete_hello(&mgr, remote_id, ClientKind::Web, &mut remote_out).await;

    // Startup MUST fail closed: no local HTTP listener, no Quick Tunnel spawn, remote kicked, Error surfaced.
    mgr.start_remote_services().await;

    assert_eq!(
        mgr.status_snapshot().remote_listen_addr,
        None,
        "local HTTP listener must NOT bind when read-only config has empty password"
    );
    assert_eq!(
        spawn_count.load(Ordering::Acquire),
        0,
        "QuickTunnelHandle must NOT spawn when read-only config has empty password"
    );
    assert!(
        !mgr.auth_guard().has_valid_password(),
        "AuthGuard must have no valid password on fail-closed"
    );

    let kick_res = tokio::time::timeout(Duration::from_secs(1), remote_out.next_frame()).await;
    assert!(
        matches!(kick_res, Ok(None)),
        "active remote client must be kicked on fail-closed; got {kick_res:?}"
    );

    let (state, logs) = mgr.remote_tunnel_snapshot();
    match &state {
        RemoteTunnelState::Error {
            message,
            retry_in_secs,
        } => {
            assert_eq!(*retry_in_secs, None);
            let lower = message.to_ascii_lowercase();
            assert!(
                lower.contains("read-only") || lower.contains("not writable"),
                "Error message should mention read-only/unwritable config, got: {message}"
            );
        }
        other => panic!("expected RemoteTunnelState::Error, got {other:?}"),
    }
    assert!(
        logs.iter().any(|l| l.level == TunnelLogLevel::Error),
        "expected sanitized Error log entry, got {logs:?}"
    );

    let local_updates = drain_controls(&mut local_out);
    assert!(
        local_updates.iter().any(|c| matches!(
            c,
            ServerControl::RemoteTunnelStatus {
                state: RemoteTunnelState::Error { retry_in_secs: None, .. },
                ..
            }
        )),
        "local client must receive fail-closed RemoteTunnelStatus; got {local_updates:?}"
    );

    // Hot-reload on the same read-only file must also remain fail-closed.
    mgr.reload_config().await;
    assert_eq!(mgr.status_snapshot().remote_listen_addr, None);
    assert_eq!(spawn_count.load(Ordering::Acquire), 0);

    set_readonly(&opts.config_path, false);
    mgr.shutdown_async().await;
}

#[tokio::test]
async fn test_password_rotation_and_local_bind_change_preserve_running_tunnel() {
    let dir = TempDirGuard::new("preserve-tunnel");
    let opts = dir.opts(true, true);
    const INITIAL_PW: &str = "initial-strong-password-1234";
    const ROTATED_PW: &str = "rotated-strong-password-5678";
    let port1 = allocate_free_port();

    std::fs::write(
        &opts.config_path,
        format!(
            "[remote]\nenabled = true\npassword = \"{INITIAL_PW}\"\nbind_addr = \"127.0.0.1\"\nport = {port1}\n"
        ),
    )
    .expect("write initial config.toml");

    let (spawner, spawn_count, shutdown_count) = make_mock_spawner();
    let mgr = ServerManager::new_with_tunnel_spawner(opts.clone(), spawner)
        .expect("ServerManager::new_with_tunnel_spawner");

    mgr.start_remote_services().await;
    tokio::task::yield_now().await;
    assert_eq!(spawn_count.load(Ordering::Acquire), 1);
    assert_eq!(shutdown_count.load(Ordering::Acquire), 0);
    assert!(matches!(
        mgr.remote_tunnel_snapshot().0,
        RemoteTunnelState::Connecting {
            stage: TunnelStage::Provisioning,
            progress_pct: 15,
            ..
        }
    ));
    let addr1 = mgr
        .status_snapshot()
        .remote_listen_addr
        .expect("initial local HTTP addr");
    assert_eq!(addr1, format!("127.0.0.1:{port1}"));

    // Connect a remote client to verify password rotation kicks it.
    let (remote_id, mut remote_out) = mgr.register_client(false, Some("sess-rot".to_string()));
    complete_hello(&mgr, remote_id, ClientKind::Web, &mut remote_out).await;

    // 1. Rotate password ONLY -> remote client kicked, AuthGuard rotated, tunnel NOT restarted!
    std::fs::write(
        &opts.config_path,
        format!(
            "[remote]\nenabled = true\npassword = \"{ROTATED_PW}\"\nbind_addr = \"127.0.0.1\"\nport = {port1}\n"
        ),
    )
    .expect("write rotated password config.toml");
    mgr.reload_config().await;

    let kick_res = tokio::time::timeout(Duration::from_secs(1), remote_out.next_frame()).await;
    assert!(
        matches!(kick_res, Ok(None)),
        "password rotation must kick active remote client; got {kick_res:?}"
    );
    assert_eq!(
        spawn_count.load(Ordering::Acquire),
        1,
        "password rotation MUST NOT restart running QuickTunnelHandle"
    );
    assert_eq!(
        shutdown_count.load(Ordering::Acquire),
        0,
        "password rotation MUST NOT shut down running QuickTunnelHandle"
    );
    let test_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    assert_eq!(
        mgr.auth_guard().verify_password(test_ip, INITIAL_PW),
        AuthResult::InvalidPassword
    );
    assert_eq!(
        mgr.auth_guard().verify_password(test_ip, ROTATED_PW),
        AuthResult::Allowed
    );

    // 2. Change local port -> local HTTP rebinds, tunnel STILL NOT restarted!
    let new_port = loop {
        let p = allocate_free_port();
        if p != port1 {
            break p;
        }
    };

    std::fs::write(
        &opts.config_path,
        format!(
            "[remote]\nenabled = true\npassword = \"{ROTATED_PW}\"\nbind_addr = \"127.0.0.1\"\nport = {new_port}\n"
        ),
    )
    .expect("write rebind port config.toml");
    mgr.reload_config().await;

    let addr2 = mgr
        .status_snapshot()
        .remote_listen_addr
        .expect("rebound local HTTP addr");
    assert_ne!(addr1, addr2, "local HTTP listener should rebind to new port");
    assert_eq!(addr2, format!("127.0.0.1:{new_port}"));
    assert_eq!(
        spawn_count.load(Ordering::Acquire),
        1,
        "local bind/port change MUST NOT restart running QuickTunnelHandle"
    );
    assert_eq!(
        shutdown_count.load(Ordering::Acquire),
        0,
        "local bind/port change MUST NOT shut down running QuickTunnelHandle"
    );

    // 3. Graceful async shutdown must shut down the running QuickTunnelHandle cleanly.
    mgr.shutdown_async().await;
    assert_eq!(
        shutdown_count.load(Ordering::Acquire),
        1,
        "shutdown_async must await QuickTunnelHandle::shutdown()"
    );
    assert_eq!(mgr.remote_tunnel_snapshot().0, RemoteTunnelState::Disabled);
}

#[tokio::test]
async fn test_clearing_password_on_reload_fails_closed_if_readonly_or_regenerates_if_writable() {
    let dir = TempDirGuard::new("clear-pw-reload");
    let opts = dir.opts(true, true);
    const INITIAL_PW: &str = "initial-strong-password-1234";
    let port = allocate_free_port();

    std::fs::write(
        &opts.config_path,
        format!(
            "[remote]\nenabled = true\npassword = \"{INITIAL_PW}\"\nbind_addr = \"127.0.0.1\"\nport = {port}\n"
        ),
    )
    .expect("write initial config.toml");

    let (spawner, spawn_count, shutdown_count) = make_mock_spawner();
    let mgr = ServerManager::new_with_tunnel_spawner(opts.clone(), spawner)
        .expect("ServerManager::new_with_tunnel_spawner");

    mgr.start_remote_services().await;
    assert_eq!(spawn_count.load(Ordering::Acquire), 1);
    assert_eq!(
        mgr.status_snapshot().remote_listen_addr.as_deref(),
        Some(format!("127.0.0.1:{port}").as_str())
    );

    // Part 1: Writable config.toml with cleared password -> regenerates 32-char password,
    // persists to disk, updates AuthGuard, kicks remote clients, preserves running tunnel!
    let (remote1_id, mut remote1_out) = mgr.register_client(false, Some("sess-1".to_string()));
    complete_hello(&mgr, remote1_id, ClientKind::Web, &mut remote1_out).await;

    std::fs::write(
        &opts.config_path,
        format!(
            "[remote]\nenabled = true\npassword = \"\"\nbind_addr = \"127.0.0.1\"\nport = {port}\n"
        ),
    )
    .expect("clear password in writable config.toml");
    mgr.reload_config().await;

    let kick1 = tokio::time::timeout(Duration::from_secs(1), remote1_out.next_frame()).await;
    assert!(
        matches!(kick1, Ok(None)),
        "clearing & regenerating password on reload must kick active remote clients; got {kick1:?}"
    );

    let (disk_cfg, _) = load_config_lenient(&opts.config_path);
    assert_eq!(
        disk_cfg.remote.password.len(),
        REMOTE_PASSWORD_GENERATED_LEN,
        "regenerated password on disk must be 32 chars"
    );
    assert!(validate_password_strength(&disk_cfg.remote.password).is_ok());
    assert_eq!(mgr.config().remote.password, disk_cfg.remote.password);

    let test_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    assert_eq!(
        mgr.auth_guard().verify_password(test_ip, INITIAL_PW),
        AuthResult::InvalidPassword
    );
    assert_eq!(
        mgr.auth_guard()
            .verify_password(test_ip, &disk_cfg.remote.password),
        AuthResult::Allowed
    );
    assert!(mgr.status_snapshot().remote_listen_addr.is_some());
    assert_eq!(
        spawn_count.load(Ordering::Acquire),
        1,
        "regenerating password on writable config must preserve running tunnel"
    );
    assert_eq!(shutdown_count.load(Ordering::Acquire), 0);

    // Part 2: Read-only config.toml with cleared password -> FAILS CLOSED:
    // stops local HTTP, shuts down running tunnel, clears AuthGuard, kicks remote clients, sets Error!
    let (local_id, mut local_out) = mgr.register_client(true, None);
    let (remote2_id, mut remote2_out) = mgr.register_client(false, Some("sess-2".to_string()));
    complete_hello(&mgr, local_id, ClientKind::LocalDesktop, &mut local_out).await;
    complete_hello(&mgr, remote2_id, ClientKind::Web, &mut remote2_out).await;

    std::fs::write(
        &opts.config_path,
        format!(
            "[remote]\nenabled = true\npassword = \"\"\nbind_addr = \"127.0.0.1\"\nport = {port}\n"
        ),
    )
    .expect("clear password before making read-only");
    set_readonly(&opts.config_path, true);

    mgr.reload_config().await;

    let kick2 = tokio::time::timeout(Duration::from_secs(1), remote2_out.next_frame()).await;
    assert!(
        matches!(kick2, Ok(None)),
        "fail-closed reload on read-only config must kick active remote clients; got {kick2:?}"
    );
    assert_eq!(
        mgr.status_snapshot().remote_listen_addr,
        None,
        "fail-closed reload must tear down local HTTP listener"
    );
    assert_eq!(
        shutdown_count.load(Ordering::Acquire),
        1,
        "fail-closed reload must gracefully shut down running QuickTunnelHandle"
    );
    assert!(
        !mgr.auth_guard().has_valid_password(),
        "fail-closed reload must clear AuthGuard password"
    );
    assert!(matches!(
        mgr.remote_tunnel_snapshot().0,
        RemoteTunnelState::Error {
            retry_in_secs: None,
            ..
        }
    ));
    let local_updates = drain_controls(&mut local_out);
    assert!(
        local_updates.iter().any(|c| matches!(
            c,
            ServerControl::RemoteTunnelStatus {
                state: RemoteTunnelState::Error { retry_in_secs: None, .. },
                ..
            }
        )),
        "local client must receive fail-closed Error update; got {local_updates:?}"
    );

    set_readonly(&opts.config_path, false);
    mgr.shutdown_async().await;
}

async fn send_ssh_tunnel_http(
    origin: &ServerTunnelOrigin,
    public_hostname: &str,
    method: Method,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: impl Into<Bytes>,
) -> (StatusCode, HeaderMap, Bytes) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(
        origin.serve_http1_stream(public_hostname.to_string(), Box::new(server_io)),
    );

    let (mut sender, conn) = http1::handshake(TokioIo::new(client_io))
        .await
        .expect("http1 handshake over SSH duplex");
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, public_hostname);
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let req = builder
        .body(Full::new(body.into()))
        .expect("build HTTP request");

    let resp = sender.send_request(req).await.expect("send HTTP request");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();

    drop(sender);
    let _ = conn_task.await;
    let _ = server_task.await;
    (status, headers, bytes)
}

#[tokio::test]
async fn test_ssh_tunnel_http_and_ws_end_to_end() {
    const TEST_PW: &str = "ssh-tunnel-strong-password-1234";
    const PUBLIC_HOST: &str = "demo.tunnl.gg";

    let dir = TempDirGuard::new("ssh-tunnel-e2e");
    let mgr = ServerManager::new(dir.opts(false, false)).expect("ServerManager::new");
    mgr.auth_guard().update_password(TEST_PW);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutting_down = Arc::new(AtomicBool::new(false));
    let origin = ServerTunnelOrigin::new(Arc::clone(&mgr), shutdown_rx, shutting_down);
    let valid_login_body = serde_json::json!({ "password": TEST_PW }).to_string();

    // 1. Valid Origin POST /_remote/login -> 200 OK + Secure, HttpOnly, SameSite=Lax cookie.
    let (status, headers, _) = send_ssh_tunnel_http(
        &origin,
        PUBLIC_HOST,
        Method::POST,
        "/_remote/login",
        &[
            ("Content-Type", "application/json"),
            ("Origin", "https://demo.tunnl.gg"),
        ],
        valid_login_body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let set_cookie = headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header on SSH tunnel login")
        .to_str()
        .expect("ASCII Set-Cookie");
    assert!(
        set_cookie.contains("HttpOnly"),
        "Set-Cookie missing HttpOnly: {set_cookie}"
    );
    assert!(
        set_cookie.contains("SameSite=Lax"),
        "Set-Cookie missing SameSite=Lax: {set_cookie}"
    );
    assert!(
        set_cookie.contains("Secure"),
        "Set-Cookie missing Secure on SSH tunnel HTTPS transport: {set_cookie}"
    );

    // 2. Cross-origin POST /_remote/login -> 403 Forbidden.
    let (evil_status, _, _) = send_ssh_tunnel_http(
        &origin,
        PUBLIC_HOST,
        Method::POST,
        "/_remote/login",
        &[
            ("Content-Type", "application/json"),
            ("Origin", "https://evil.example"),
        ],
        valid_login_body,
    )
    .await;
    assert_eq!(evil_status, StatusCode::FORBIDDEN);

    // 3. GET /ws with Connection: keep-alive, Upgrade + Upgrade: websocket + valid Origin +
    //    X-Remote-Password -> 101 Switching Protocols and live binary WireFrame round-trip!
    {
        let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(
            origin.serve_http1_stream(PUBLIC_HOST.to_string(), Box::new(server_io)),
        );

        let ws_key = "dGhlIHNhbXBsZSBub25jZQ==";
        let expected_accept = derive_accept_key(ws_key.as_bytes());
        let raw_upgrade = format!(
            "GET /ws HTTP/1.1\r\n\
             Host: {PUBLIC_HOST}\r\n\
             Connection: keep-alive, Upgrade\r\n\
             Upgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Origin: https://{PUBLIC_HOST}\r\n\
             {REMOTE_PASSWORD_HEADER}: {TEST_PW}\r\n\r\n"
        );
        client_io
            .write_all(raw_upgrade.as_bytes())
            .await
            .expect("write WS upgrade request");
        client_io.flush().await.expect("flush WS upgrade request");

        // Read HTTP/1.1 101 response headers byte-by-byte so no WebSocket frame bytes are over-read.
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let n = tokio::time::timeout(Duration::from_secs(2), client_io.read(&mut byte))
                .await
                .expect("WS upgrade header timeout")
                .expect("WS upgrade header read");
            assert_eq!(n, 1, "unexpected EOF before 101 headers completed");
            head.push(byte[0]);
            assert!(head.len() < 8192, "101 response headers unexpectedly large");
        }
        let head_str = String::from_utf8(head).expect("UTF-8 101 headers");
        assert!(
            head_str.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
            "expected 101 Switching Protocols, got: {head_str:?}"
        );
        assert!(
            head_str
                .to_ascii_lowercase()
                .contains(&format!("sec-websocket-accept: {}", expected_accept.to_ascii_lowercase())),
            "missing matching Sec-WebSocket-Accept in 101 response: {head_str:?}"
        );

        let mut ws_stream = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;

        let hello = WireFrame::client_control(&ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::RemoteDesktop,
            vt_build_id: Some("ssh-e2e-test".to_string()),
            supports_snapshot: false,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        })
        .expect("encode Hello frame");
        ws_stream
            .send(Message::Binary(try_encode_frame(&hello).unwrap()))
            .await
            .expect("send binary Hello");

        let welcome_msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .expect("Welcome timeout")
            .expect("Welcome stream item")
            .expect("Welcome WS frame");
        let Message::Binary(welcome_bytes) = welcome_msg else {
            panic!("expected Binary Welcome frame, got {welcome_msg:?}");
        };
        assert!(matches!(
            decode_frame(&welcome_bytes)
                .unwrap()
                .parse_server_control()
                .unwrap()
                .unwrap(),
            ServerControl::Welcome { is_local: false, .. }
        ));

        let snap_msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .expect("StateSnapshot timeout")
            .expect("StateSnapshot stream item")
            .expect("StateSnapshot WS frame");
        let Message::Binary(snap_bytes) = snap_msg else {
            panic!("expected Binary StateSnapshot frame, got {snap_msg:?}");
        };
        assert!(matches!(
            decode_frame(&snap_bytes)
                .unwrap()
                .parse_server_control()
                .unwrap()
                .unwrap(),
            ServerControl::StateSnapshot { .. }
        ));

        let ping = WireFrame::client_control(&ClientControl::Ping { nonce: 4242 }).unwrap();
        ws_stream
            .send(Message::Binary(try_encode_frame(&ping).unwrap()))
            .await
            .expect("send binary Ping");
        let pong_msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .expect("Pong timeout")
            .expect("Pong stream item")
            .expect("Pong WS frame");
        let Message::Binary(pong_bytes) = pong_msg else {
            panic!("expected Binary Pong frame, got {pong_msg:?}");
        };
        assert!(matches!(
            decode_frame(&pong_bytes)
                .unwrap()
                .parse_server_control()
                .unwrap()
                .unwrap(),
            ServerControl::Pong { nonce: 4242 }
        ));

        let _ = ws_stream.close(None).await;
        drop(ws_stream);
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    }

    // 4. Spoofed X-Forwarded-For: 1.2.3.4 with wrong password rate-limits under 0.0.0.0.
    let bad_login_body = serde_json::json!({ "password": "wrong-password-123456" }).to_string();
    for attempt in 0..PER_IP_MAX_FAILS {
        let (st, _, _) = send_ssh_tunnel_http(
            &origin,
            PUBLIC_HOST,
            Method::POST,
            "/_remote/login",
            &[
                ("Content-Type", "application/json"),
                ("Origin", "https://demo.tunnl.gg"),
                ("X-Forwarded-For", "1.2.3.4"),
            ],
            bad_login_body.clone(),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::UNAUTHORIZED,
            "attempt {attempt} should fail with 401 before rate limit kicks in"
        );
    }

    let (rl_status, _, _) = send_ssh_tunnel_http(
        &origin,
        PUBLIC_HOST,
        Method::POST,
        "/_remote/login",
        &[
            ("Content-Type", "application/json"),
            ("Origin", "https://demo.tunnl.gg"),
            ("X-Forwarded-For", "1.2.3.4"),
        ],
        bad_login_body,
    )
    .await;
    assert_eq!(rl_status, StatusCode::TOO_MANY_REQUESTS);

    // Confirm accounting happened strictly under 0.0.0.0, NOT spoofed 1.2.3.4.
    assert!(matches!(
        mgr.auth_guard()
            .verify_password(IpAddr::V4(Ipv4Addr::UNSPECIFIED), TEST_PW),
        AuthResult::RateLimited { .. }
    ));
    assert_eq!(
        mgr.auth_guard()
            .verify_password(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), TEST_PW),
        AuthResult::Allowed
    );

    let _ = shutdown_tx.send(true);
    mgr.shutdown_async().await;
}

#[tokio::test]
async fn test_ssh_tunnel_login_body_timeout_returns_408() {
    const TEST_PW: &str = "ssh-tunnel-timeout-password-1234";
    const PUBLIC_HOST: &str = "demo.tunnl.gg";

    let dir = TempDirGuard::new("ssh-tunnel-login-timeout");
    let mgr = ServerManager::new(dir.opts(false, false)).expect("ServerManager::new");
    mgr.auth_guard().update_password(TEST_PW);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutting_down = Arc::new(AtomicBool::new(false));
    let origin = ServerTunnelOrigin::new(Arc::clone(&mgr), shutdown_rx, shutting_down);

    tokio::time::pause();

    let (mut client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(
        origin.serve_http1_stream(PUBLIC_HOST.to_string(), Box::new(server_io)),
    );

    // Send POST /_remote/login headers declaring a 32-byte body, then stall without sending body.
    let stalled_req = format!(
        "POST /_remote/login HTTP/1.1\r\n\
         Host: {PUBLIC_HOST}\r\n\
         Origin: https://{PUBLIC_HOST}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: 32\r\n\r\n"
    );
    client_io
        .write_all(stalled_req.as_bytes())
        .await
        .expect("write stalled login headers");
    client_io.flush().await.expect("flush stalled login headers");

    // Let the server parse headers and register the 10s login body read timeout.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    // Advance paused virtual clock past the 10s LOGIN_BODY_READ_TIMEOUT.
    tokio::time::advance(Duration::from_secs(11)).await;

    let mut resp_buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), client_io.read_to_end(&mut resp_buf))
        .await
        .expect("timed out waiting for 408 response after clock advance")
        .expect("read 408 response");
    let resp_str = String::from_utf8_lossy(&resp_buf);
    assert!(
        resp_str.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
        "expected HTTP 408 Request Timeout, got: {resp_str:?}"
    );
    assert!(
        resp_str.contains("login request body timed out"),
        "expected login body timeout error message, got: {resp_str:?}"
    );

    let _ = server_task.await;
    let _ = shutdown_tx.send(true);
    mgr.shutdown_async().await;
}
