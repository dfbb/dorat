use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dorat_core::security::normalize_remote_host;
use dorat_gui::single_instance::{
    SingleInstanceBindError, SingleInstanceCmd, SingleInstanceServer,
    single_instance_endpoint_path, try_notify_existing_gui,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("dorat-si-{label}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn test_single_instance_cmd_debug_redacts_password() {
    let activate_dbg = format!("{:?}", SingleInstanceCmd::Activate);
    assert_eq!(activate_dbg, "Activate");

    let url = normalize_remote_host("https://bright-otter.trycloudflare.com", false)
        .expect("valid https url");
    let secret = "SuperSecretRemotePassword_987654321";
    let cmd = SingleInstanceCmd::ConnectRemote {
        url,
        password: secret.to_string(),
    };
    let rendered = format!("{cmd:?}");
    assert!(
        rendered.contains("[REDACTED]"),
        "SingleInstanceCmd::ConnectRemote Debug must redact password: {rendered}"
    );
    assert!(
        !rendered.contains(secret),
        "SingleInstanceCmd::ConnectRemote Debug must never leak password: {rendered}"
    );
    assert!(
        rendered.contains("https://bright-otter.trycloudflare.com"),
        "SingleInstanceCmd::ConnectRemote Debug should retain url: {rendered}"
    );
}

#[test]
fn test_single_instance_server_delivers_activate_and_connect_remote() {
    let state_dir = unique_temp_dir("deliver");
    let endpoint = single_instance_endpoint_path(&state_dir);
    #[cfg(windows)]
    assert!(
        endpoint
            .to_string_lossy()
            .starts_with(r"\\.\pipe\dorat-gui-"),
        "unexpected Windows pipe path: {}",
        endpoint.display()
    );
    #[cfg(unix)]
    assert!(
        endpoint.ends_with("gui.sock"),
        "unexpected Unix socket path: {}",
        endpoint.display()
    );

    // No running server yet -> Ok(false).
    assert!(
        !try_notify_existing_gui(&state_dir, &SingleInstanceCmd::Activate)
            .expect("notify without server")
    );

    let (tx, rx) = mpsc::channel();
    let server = SingleInstanceServer::bind(
        &state_dir,
        Arc::new(move |cmd| {
            let _ = tx.send(cmd);
        }),
    )
    .expect("bind first single-instance server");

    // Second bind on the same state_dir MUST fail with AlreadyRunning.
    let second = SingleInstanceServer::bind(&state_dir, Arc::new(|_| {}));
    assert!(
        matches!(second, Err(SingleInstanceBindError::AlreadyRunning)),
        "expected AlreadyRunning on second bind"
    );

    // Deliver Activate command.
    assert!(
        try_notify_existing_gui(&state_dir, &SingleInstanceCmd::Activate).expect("notify Activate")
    );
    let got_activate = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("receive Activate");
    assert_eq!(got_activate, SingleInstanceCmd::Activate);

    // Deliver ConnectRemote command.
    let url = normalize_remote_host("https://demo-tunnel.trycloudflare.com", false)
        .expect("valid https url");
    let expected_remote = SingleInstanceCmd::ConnectRemote {
        url,
        password: "remote-handoff-secret-password".to_string(),
    };
    assert!(try_notify_existing_gui(&state_dir, &expected_remote).expect("notify ConnectRemote"));
    let got_remote = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("receive ConnectRemote");
    assert_eq!(got_remote, expected_remote);

    // Drop server -> cleans up listener and subsequent notify returns Ok(false).
    drop(server);
    assert!(
        !try_notify_existing_gui(&state_dir, &SingleInstanceCmd::Activate)
            .expect("notify after drop")
    );

    let _ = std::fs::remove_dir_all(&state_dir);
}

#[cfg(unix)]
#[test]
fn test_single_instance_unix_long_state_dir_fallback_permissions_and_stale_recovery() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let base = unique_temp_dir("long");
    let long_state_dir = base
        .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    std::fs::create_dir_all(&long_state_dir).expect("create deep state_dir");

    let direct_path = long_state_dir.join("gui.sock");
    assert!(
        direct_path.as_os_str().as_bytes().len() > 110,
        "test precondition requires direct path > 110 bytes, got {}",
        direct_path.as_os_str().as_bytes().len()
    );

    let fallback_sock = single_instance_endpoint_path(&long_state_dir);
    assert!(
        fallback_sock.as_os_str().as_bytes().len() < 100,
        "Unix fallback socket path must stay < 100 bytes: {}",
        fallback_sock.display()
    );
    assert!(
        fallback_sock.to_string_lossy().starts_with("/tmp/dorat-"),
        "expected /tmp/dorat-<uid>-<hash>/gui.sock fallback, got {}",
        fallback_sock.display()
    );

    let (tx, rx) = mpsc::channel();
    let server = SingleInstanceServer::bind(
        &long_state_dir,
        Arc::new(move |cmd| {
            let _ = tx.send(cmd);
        }),
    )
    .expect("bind on long state_dir via /tmp fallback");

    let fallback_parent = fallback_sock.parent().expect("fallback parent");
    let parent_mode = std::fs::symlink_metadata(fallback_parent)
        .expect("parent metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(parent_mode, 0o700, "fallback parent dir must be 0700");

    let sock_mode = std::fs::symlink_metadata(&fallback_sock)
        .expect("socket metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(sock_mode, 0o600, "gui.sock must have 0600 permissions");

    assert!(
        try_notify_existing_gui(&long_state_dir, &SingleInstanceCmd::Activate)
            .expect("notify fallback socket")
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2))
            .expect("receive Activate via fallback"),
        SingleInstanceCmd::Activate
    );

    drop(server);
    assert!(!fallback_sock.exists(), "Drop must remove gui.sock cleanly");

    // Simulate a stale Unix socket (listener dropped without unlinking file).
    let stale_listener = UnixListener::bind(&fallback_sock).expect("create stale socket");
    drop(stale_listener);
    assert!(fallback_sock.exists());

    // `try_notify_existing_gui` must detect ECONNREFUSED, clean up stale socket, and return Ok(false).
    assert!(
        !try_notify_existing_gui(&long_state_dir, &SingleInstanceCmd::Activate)
            .expect("notify stale socket")
    );
    assert!(
        !fallback_sock.exists(),
        "try_notify_existing_gui must unlink stale gui.sock"
    );

    // `SingleInstanceServer::bind` must also recover cleanly when a stale socket exists on disk.
    let stale_listener2 = UnixListener::bind(&fallback_sock).expect("create stale socket 2");
    drop(stale_listener2);
    assert!(fallback_sock.exists());

    let (tx2, rx2) = mpsc::channel();
    let server2 = SingleInstanceServer::bind(
        &long_state_dir,
        Arc::new(move |cmd| {
            let _ = tx2.send(cmd);
        }),
    )
    .expect("bind must recover from stale socket");
    assert!(
        try_notify_existing_gui(&long_state_dir, &SingleInstanceCmd::Activate)
            .expect("notify recovered server")
    );
    assert_eq!(
        rx2.recv_timeout(Duration::from_secs(2))
            .expect("receive Activate after recovery"),
        SingleInstanceCmd::Activate
    );

    drop(server2);
    let _ = std::fs::remove_dir_all(fallback_parent);
    let _ = std::fs::remove_dir_all(&base);
}
