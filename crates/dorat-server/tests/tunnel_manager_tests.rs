use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dorat_core::config::{RemoteConfig, load_config_lenient};
use dorat_core::protocol::{
    ClientControl, ClientKind, MAX_TUNNEL_LOG_ENTRIES, PROTOCOL_VERSION, RemoteTunnelState,
    ServerControl, TunnelLogEntry, TunnelLogLevel, TunnelStage,
};
use dorat_core::security::{AuthResult, REMOTE_PASSWORD_GENERATED_LEN, validate_password_strength};
use dorat_server::{ClientOutbound, ServerManager, ServerOpts, TunnelSpawner};
use dorat_tunnel::{
    QuickTunnelCredentials, TunnelBackend, TunnelError, TunnelEvent,
    spawn_quick_tunnel_with_backend,
};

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
