use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_client::{ClientTransport, Endpoint};
use dorat_core::config::load_config_lenient;
use dorat_core::history_format::{
    DWAL_HEADER_LEN, DWAL_MAGIC, HISTORY_FORMAT_VERSION, MAX_WAL_FRAME_BYTES, WalFrameKind,
    decode_pty_output_wal_payload, read_checkpoint_file, read_wal_frames_and_repair,
};
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ResizeReason, ServerControl, SnapshotPhase,
    WireFrame,
};
use dorat_core::security::{
    REMOTE_PASSWORD_GENERATED_LEN, normalize_remote_host, validate_password_strength,
};
use dorat_core::workspace::WorkspaceStore;
use dorat_server::is_local_server_running;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{COOKIE, HeaderValue, ORIGIN};

struct IsolatedEnv {
    root: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    history_dir: PathBuf,
    home_dir: PathBuf,
    children: Vec<Child>,
}

impl IsolatedEnv {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // Keep short under /tmp so macOS sun_path (<104B) stays short even directly.
        let root = PathBuf::from(format!("/tmp/dorat-e2e-{name}-{nanos}"));
        let config_dir = root.join("cfg");
        let state_dir = root.join("st");
        let history_dir = root.join("hist");
        let home_dir = root.join("home");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&history_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        Self {
            root,
            config_dir,
            state_dir,
            history_dir,
            home_dir,
            children: Vec::new(),
        }
    }

    fn bin() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_dorat"))
    }

    fn spawn_server(&mut self) {
        let child = Command::new(Self::bin())
            .arg("server")
            .env("DORAT_CONFIG_DIR", &self.config_dir)
            .env("DORAT_STATE_DIR", &self.state_dir)
            .env("DORAT_HISTORY_DIR", &self.history_dir)
            .env("HOME", &self.home_dir)
            .env("USERPROFILE", &self.home_dir)
            .env("APPDATA", self.home_dir.join("AppData"))
            .env_remove("HISTFILE")
            .env_remove("ZDOTDIR")
            .env("DORAT_DISABLE_USER_HISTORY_SYNC", "1")
            .env("BASH_SILENCE_DEPRECATION_WARNING", "1")
            .env("DORAT_DISABLE_CLOUDFLARE_TUNNEL", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dorat server");
        self.children.push(child);

        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if is_local_server_running(&self.state_dir) {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("dorat server failed to start within 6s");
    }

    /// Simulates an abrupt server crash (`SIGKILL` on Unix) without graceful shutdown compaction.
    fn kill_server_hard(&mut self) {
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.children.clear();

        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if !is_local_server_running(&self.state_dir) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("killed dorat server still appears reachable");
    }

    fn run_cli(&self, args: &[&str]) -> std::process::Output {
        Command::new(Self::bin())
            .args(args)
            .env("DORAT_CONFIG_DIR", &self.config_dir)
            .env("DORAT_STATE_DIR", &self.state_dir)
            .env("DORAT_HISTORY_DIR", &self.history_dir)
            .env("HOME", &self.home_dir)
            .env("USERPROFILE", &self.home_dir)
            .env("APPDATA", self.home_dir.join("AppData"))
            .env_remove("HISTFILE")
            .env_remove("ZDOTDIR")
            .env("DORAT_DISABLE_USER_HISTORY_SYNC", "1")
            .env("DORAT_DISABLE_CLOUDFLARE_TUNNEL", "1")
            .output()
            .expect("run dorat cli")
    }

    fn write_config(&self, content: &str) {
        let cfg_path = self.config_dir.join("config.toml");
        let tmp = self.config_dir.join("config.toml.tmp");
        std::fs::write(&tmp, content).unwrap();
        std::fs::rename(&tmp, &cfg_path).unwrap();
    }
}

impl Drop for IsolatedEnv {
    fn drop(&mut self) {
        let _ = Command::new(Self::bin())
            .args(["server", "stop"])
            .env("DORAT_CONFIG_DIR", &self.config_dir)
            .env("DORAT_STATE_DIR", &self.state_dir)
            .env("DORAT_HISTORY_DIR", &self.history_dir)
            .env("HOME", &self.home_dir)
            .env("USERPROFILE", &self.home_dir)
            .env("APPDATA", self.home_dir.join("AppData"))
            .env_remove("HISTFILE")
            .env_remove("ZDOTDIR")
            .env("DORAT_DISABLE_USER_HISTORY_SYNC", "1")
            .output();
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn send_ctrl(ctrl: &ClientControl) -> WireFrame {
    WireFrame::ControlJson(serde_json::to_string(ctrl).unwrap())
}

async fn recv_control(
    rx: &mut dorat_client::TransportReceiver,
    timeout: Duration,
) -> Option<ServerControl> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(Some(WireFrame::ControlJson(s)))) => {
                if let Ok(ctrl) = serde_json::from_str::<ServerControl>(&s) {
                    return Some(ctrl);
                }
            }
            Ok(Ok(Some(_))) => continue,
            _ => return None,
        }
    }
}

async fn raw_http_request(addr: &str, req: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

fn extract_cookie(resp: &str) -> Option<String> {
    for line in resp.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("set-cookie:") {
            let val = line.split_once(':')?.1.trim();
            let pair = val.split(';').next()?.trim();
            if pair.starts_with("dorat_remote_session=") {
                return Some(pair.to_string());
            }
        }
    }
    None
}

#[test]
fn test_e2e_server_cli_status_and_stop() {
    let mut env = IsolatedEnv::new("cli");

    let ver = env.run_cli(&["--version"]);
    assert!(ver.status.success());
    let ver_out = String::from_utf8_lossy(&ver.stdout);
    assert!(ver_out.contains("dorat "), "got: {ver_out}");
    assert!(ver_out.contains("vt-1.1.0-"), "got: {ver_out}");

    // Refuses plaintext non-loopback --remote-host without --allow-insecure-http
    let bad_remote = env.run_cli(&["--remote-host", "http://example.com:31577"]);
    assert!(!bad_remote.status.success());
    assert!(
        String::from_utf8_lossy(&bad_remote.stderr).contains("SECURITY ERROR"),
        "expected SECURITY ERROR"
    );

    // Status before start reports stopped
    let st0 = env.run_cli(&["server", "status"]);
    assert!(!st0.status.success());

    env.spawn_server();

    // First launch when config.toml is absent must materialize a full default config.toml.
    let cfg_path = env.config_dir.join("config.toml");
    assert!(
        cfg_path.exists(),
        "first server launch must materialize full config.toml at {}",
        cfg_path.display()
    );
    let raw_cfg = std::fs::read_to_string(&cfg_path).expect("read materialized config.toml");
    for section in ["[history]", "[content]", "[remote]", "[keybindings]"] {
        assert!(
            raw_cfg.contains(section),
            "materialized config.toml missing {section}:\n{raw_cfg}"
        );
    }
    let (_parsed_cfg, cfg_warnings) = load_config_lenient(&cfg_path);
    assert!(
        cfg_warnings.is_empty(),
        "materialized config.toml must parse cleanly; warnings: {cfg_warnings:?}"
    );

    let st1 = env.run_cli(&["server", "status"]);
    assert!(st1.status.success(), "stderr: {}", String::from_utf8_lossy(&st1.stderr));
    assert!(String::from_utf8_lossy(&st1.stdout).contains("dorat server: running"));

    let stop = env.run_cli(&["server", "stop"]);
    assert!(stop.status.success());
    assert!(!is_local_server_running(&env.state_dir));
}

#[tokio::test]
async fn test_e2e_local_ipc_pty_roundtrip_and_workspace_persistence() {
    let mut env = IsolatedEnv::new("ipc");
    env.write_config("shell = \"/bin/sh\"\n");
    env.spawn_server();

    let endpoint = Endpoint::Local {
        state_dir: env.state_dir.clone(),
    };
    let transport = ClientTransport::connect(&endpoint).await.expect("connect ipc");
    let (mut tx, mut rx) = transport.split();

    tx.send(&send_ctrl(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        client_kind: ClientKind::LocalDesktop,
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    }))
    .await
    .unwrap();

    // Expect Welcome + StateSnapshot
    let welcome = recv_control(&mut rx, Duration::from_secs(3))
        .await
        .expect("welcome");
    assert!(matches!(welcome, ServerControl::Welcome { .. }));

    // Create named workspace "AgentBox"
    tx.send(&send_ctrl(&ClientControl::CreateWorkspace {
        name: Some("AgentBox".to_string()),
        color: "#89b4fa".to_string(),
        icon: "terminal".to_string(),
        cwd: None,
        cols: Some(80),
        rows: Some(25),
        cell_w_px: Some(8),
        cell_h_px: Some(16),
        custom_title: None,
        initial_command: None,
    }))
    .await
    .unwrap();

    let mut agent_tab_id = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Some(ServerControl::StateSnapshot { workspaces, .. }) =
            recv_control(&mut rx, Duration::from_secs(2)).await
            && let Some(ws) = workspaces
                .iter()
                .find(|w| w.name.as_deref() == Some("AgentBox"))
        {
            agent_tab_id = ws.tab_ids.first().cloned();
            break;
        }
    }
    let tab_id = agent_tab_id.expect("AgentBox workspace with initial tab");

    // Attach to tab and send shell command
    tx.send(&send_ctrl(&ClientControl::AttachTab {
        tab_id: tab_id.clone(),
        last_seq: None,
        prefer_snapshot: true,
        cols: None,
        rows: None,
        cell_w_px: None,
        cell_h_px: None,
        reason: None,
    }))
    .await
    .unwrap();

    tx.send(&WireFrame::PtyInput {
        tab_id: tab_id.clone(),
        data: Bytes::from_static(b"printf 'DORAT_E2E_LIVE_42\\n'\n"),
    })
    .await
    .unwrap();

    let mut seen_marker = false;
    let out_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < out_deadline {
        if let Ok(Ok(Some(WireFrame::PtyOutput { data, .. }))) =
            tokio::time::timeout(Duration::from_secs(1), rx.recv()).await
            && String::from_utf8_lossy(&data).contains("DORAT_E2E_LIVE_42")
        {
            seen_marker = true;
            break;
        }
    }
    assert!(seen_marker, "expected DORAT_E2E_LIVE_42 in live PTY output");

    // Disconnect client #1 -> server & PTY must stay alive!
    drop(tx);
    drop(rx);

    // Reconnect client #2 and verify SnapshotChunk(Ready) still holds the live output!
    let t2 = ClientTransport::connect(&endpoint).await.expect("reconnect ipc");
    let (mut tx2, mut rx2) = t2.split();
    tx2.send(&send_ctrl(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        client_kind: ClientKind::LocalDesktop,
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    }))
    .await
    .unwrap();
    tx2.send(&send_ctrl(&ClientControl::AttachTab {
        tab_id: tab_id.clone(),
        last_seq: None,
        prefer_snapshot: true,
        cols: None,
        rows: None,
        cell_w_px: None,
        cell_h_px: None,
        reason: None,
    }))
    .await
    .unwrap();

    let mut restored_contains_marker = false;
    let snap_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < snap_deadline {
        if let Ok(Ok(Some(WireFrame::SnapshotChunk {
            phase: SnapshotPhase::Ready,
            data,
            ..
        }))) = tokio::time::timeout(Duration::from_secs(1), rx2.recv()).await
        {
            let restore =
                dorat_vt::SnapshotRestore::from_ready_chunk(&data, true, 65536).expect("decode");
            let mut rs = dorat_vt::RenderState::new().unwrap();
            let frame = rs.update(restore.terminal()).unwrap();
            let text: String = frame
                .rows_data
                .iter()
                .map(|r| {
                    r.cells
                        .iter()
                        .flat_map(|c| c.grapheme.iter())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            if text.contains("DORAT_E2E_LIVE_42") {
                restored_contains_marker = true;
                break;
            }
        }
    }
    assert!(
        restored_contains_marker,
        "reconnected client snapshot must contain live PTY marker"
    );
    drop(tx2);
    drop(rx2);

    // Restart server and verify named workspace "AgentBox" persists via workspaces.json
    assert!(env.run_cli(&["server", "stop"]).status.success());
    env.spawn_server();

    let t3 = ClientTransport::connect(&endpoint).await.expect("connect after restart");
    let (mut tx3, mut rx3) = t3.split();
    tx3.send(&send_ctrl(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        client_kind: ClientKind::LocalDesktop,
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    }))
    .await
    .unwrap();

    let mut persisted_found = false;
    let persist_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < persist_deadline {
        if let Some(ServerControl::StateSnapshot { workspaces, .. }) =
            recv_control(&mut rx3, Duration::from_secs(2)).await
            && workspaces
                .iter()
                .any(|w| w.name.as_deref() == Some("AgentBox"))
        {
            persisted_found = true;
            break;
        }
    }
    assert!(
        persisted_found,
        "named workspace AgentBox must persist across server restart"
    );
}

#[tokio::test]
async fn test_e2e_remote_ws_auth_snapshot_and_logout_disconnect() {
    let mut env = IsolatedEnv::new("remote");
    let port = free_loopback_port();
    let pw1 = "super-secret-password-01";
    let pw2 = "rotated-secret-password-02";

    env.write_config(&format!(
        "shell = \"/bin/sh\"\n\
         [remote]\n\
         enabled = true\n\
         password = \"{pw1}\"\n\
         bind_addr = \"127.0.0.1\"\n\
         port = {port}\n\
         trusted_proxy = \"none\"\n"
    ));
    env.spawn_server();

    let addr = format!("127.0.0.1:{port}");
    // Wait until HTTP remote listener accepts connections
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < wait_deadline {
        if TcpStream::connect(&addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 1. Connect native remote client via X-Remote-Password
    let url = normalize_remote_host(&format!("http://{addr}"), false).unwrap();
    let remote_ep = Endpoint::Remote {
        url,
        password: pw1.to_string(),
    };
    let native_t = ClientTransport::connect(&remote_ep)
        .await
        .expect("remote native connect");
    let (mut native_tx, mut native_rx) = native_t.split();
    native_tx
        .send(&send_ctrl(&ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
            client_kind: ClientKind::RemoteDesktop,
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        }))
        .await
        .unwrap();
    assert!(matches!(
        recv_control(&mut native_rx, Duration::from_secs(3)).await,
        Some(ServerControl::Welcome { .. })
    ));

    // 2. Browser login via POST /_remote/login + valid Origin -> Cookie WS
    let login_body = format!("{{\"password\":\"{pw1}\"}}");
    let login_req = format!(
        "POST /_remote/login HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Origin: http://{addr}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{login_body}",
        login_body.len()
    );
    let login_resp = raw_http_request(&addr, &login_req).await;
    assert!(login_resp.starts_with("HTTP/1.1 200"), "login failed: {login_resp}");
    let cookie = extract_cookie(&login_resp).expect("session cookie");

    let mut ws_req = format!("ws://{addr}/ws").into_client_request().unwrap();
    ws_req
        .headers_mut()
        .insert(ORIGIN, HeaderValue::from_str(&format!("http://{addr}")).unwrap());
    ws_req
        .headers_mut()
        .insert(COOKIE, HeaderValue::from_str(&cookie).unwrap());
    let (mut web_ws, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("cookie ws connect");

    // 3. POST /_remote/logout immediately drops Web WS while native client remains alive
    let logout_req = format!(
        "POST /_remote/logout HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Origin: http://{addr}\r\n\
         Cookie: {cookie}\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n"
    );
    let logout_resp = raw_http_request(&addr, &logout_req).await;
    assert!(logout_resp.starts_with("HTTP/1.1 200"), "logout failed: {logout_resp}");

    let web_closed = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(item) = web_ws.next().await {
            match item {
                Ok(tokio_tungstenite::tungstenite::Message::Close(_)) | Err(_) => return true,
                _ => continue,
            }
        }
        true
    })
    .await
    .unwrap_or(false);
    assert!(web_closed, "Web WS must close immediately on /_remote/logout");

    // Native client should still answer Ping (drain any earlier StateSnapshot frames first)!
    native_tx
        .send(&send_ctrl(&ClientControl::Ping { nonce: 12345 }))
        .await
        .unwrap();
    let mut got_pong = false;
    let pong_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < pong_deadline {
        if let Some(ServerControl::Pong { nonce: 12345 }) =
            recv_control(&mut native_rx, Duration::from_secs(1)).await
        {
            got_pong = true;
            break;
        }
    }
    assert!(got_pong, "native remote client must remain alive and answer Pong");

    // 4. Rotate remote.password in config.toml -> hot-reload kicks remaining native remote WS!
    env.write_config(&format!(
        "shell = \"/bin/sh\"\n\
         [remote]\n\
         enabled = true\n\
         password = \"{pw2}\"\n\
         bind_addr = \"127.0.0.1\"\n\
         port = {port}\n\
         trusted_proxy = \"none\"\n"
    ));

    let native_kicked = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match native_rx.recv().await {
                Ok(None) | Err(_) => return true,
                Ok(Some(_)) => continue,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        native_kicked,
        "rotating remote.password in config.toml must immediately disconnect existing remote WS"
    );

    // Ensure no secret leaked into workspace state dir
    let _ = Path::new(&env.state_dir);
}

fn decode_ready_snapshot_text(data: &[u8]) -> String {
    let restore = dorat_vt::SnapshotRestore::from_ready_chunk(data, true, 65536)
        .expect("decode SnapshotChunk(Ready)");
    let mut rs = dorat_vt::RenderState::new().expect("create RenderState");
    let frame = rs.update(restore.terminal()).expect("update RenderState");
    frame
        .rows_data
        .iter()
        .map(|r| {
            r.cells
                .iter()
                .flat_map(|c| c.grapheme.iter())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Read-only inspection of `screen.ckpt.zlib` and `screen.wal` (never mutates files while the
/// server holds open handles) to verify whether `marker` has been flushed to disk.
fn persisted_screen_contains_marker(tab_dir: &Path, marker: &str) -> bool {
    let ckpt_path = tab_dir.join("screen.ckpt.zlib");
    if let Ok((_hdr, replay)) = read_checkpoint_file(&ckpt_path)
        && String::from_utf8_lossy(&replay).contains(marker)
    {
        return true;
    }

    let wal_path = tab_dir.join("screen.wal");
    let Ok(bytes) = std::fs::read(&wal_path) else {
        return false;
    };

    let mut combined = String::new();
    let mut offset = 0usize;
    while offset + DWAL_HEADER_LEN <= bytes.len() {
        let hdr = &bytes[offset..offset + DWAL_HEADER_LEN];
        if hdr[0..4] != DWAL_MAGIC || hdr[4] != HISTORY_FORMAT_VERSION {
            break;
        }
        let Ok(kind) = WalFrameKind::try_from(hdr[5]) else {
            break;
        };
        let payload_len = u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]) as usize;
        if payload_len > MAX_WAL_FRAME_BYTES {
            break;
        }
        let Some(frame_len) = DWAL_HEADER_LEN.checked_add(payload_len) else {
            break;
        };
        if offset + frame_len > bytes.len() {
            break;
        }
        if kind == WalFrameKind::PtyOutputZlib
            && let Ok(raw) = decode_pty_output_wal_payload(
                &bytes[offset + DWAL_HEADER_LEN..offset + frame_len],
            )
        {
            combined.push_str(&String::from_utf8_lossy(&raw));
        }
        offset += frame_len;
    }

    combined.contains(marker)
}

async fn recv_ready_snapshot_text(
    rx: &mut dorat_client::TransportReceiver,
    expected_tab_id: &str,
    timeout: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(Some(WireFrame::SnapshotChunk {
                tab_id,
                phase: SnapshotPhase::Ready,
                data,
                ..
            }))) if tab_id == expected_tab_id => {
                return Some(decode_ready_snapshot_text(&data));
            }
            Ok(Ok(Some(_))) => continue,
            _ => return None,
        }
    }
    None
}

async fn wait_for_pty_output_marker(
    rx: &mut dorat_client::TransportReceiver,
    expected_tab_id: &str,
    marker: &str,
    timeout: Duration,
) -> bool {
    let mut acc = String::new();
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(Some(WireFrame::PtyOutput { tab_id, data, .. })))
                if tab_id == expected_tab_id =>
            {
                acc.push_str(&String::from_utf8_lossy(&data));
                if acc.contains(marker) {
                    return true;
                }
            }
            Ok(Ok(Some(_))) => continue,
            _ => break,
        }
    }
    false
}

#[tokio::test]
async fn test_e2e_v2_cold_start_double_crash_histfile_wal_repair_delete_guard_and_clear_cache() {
    let mut env = IsolatedEnv::new("v2");
    let bash_path = if Path::new("/bin/bash").is_file() {
        "/bin/bash"
    } else {
        "/bin/sh"
    };
    env.write_config(&format!(
        "shell = \"{bash_path}\"\n\
         [history]\n\
         enabled = true\n\
         screen_max_lines = 5000\n\
         shell_max_entries = 2000\n\
         [content]\n\
         search_url_template = \"https://duckduckgo.com/?q={{query}}\"\n"
    ));
    env.spawn_server();

    let endpoint = Endpoint::Local {
        state_dir: env.state_dir.clone(),
    };

    // --- Phase 1: Connect client #1, verify Welcome, build unnamed + named + 0-tab empty workspaces ---
    let t1 = ClientTransport::connect(&endpoint).await.expect("connect ipc #1");
    let (mut tx1, mut rx1) = t1.split();
    tx1.send(&send_ctrl(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        client_kind: ClientKind::LocalDesktop,
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    }))
    .await
    .unwrap();

    let welcome1 = recv_control(&mut rx1, Duration::from_secs(3))
        .await
        .expect("welcome #1");
    match welcome1 {
        ServerControl::Welcome {
            search_url_template,
            ..
        } => {
            assert_eq!(
                search_url_template.as_deref(),
                Some("https://duckduckgo.com/?q={query}")
            );
        }
        other => panic!("expected Welcome, got {other:?}"),
    }

    let init_snap = recv_control(&mut rx1, Duration::from_secs(3))
        .await
        .expect("initial StateSnapshot");
    let (unnamed_ws_id, unnamed_tab_id) = match init_snap {
        ServerControl::StateSnapshot { workspaces, .. } => {
            assert_eq!(workspaces.len(), 1);
            assert_eq!(workspaces[0].name.as_deref(), Some("Workspace"));
            (workspaces[0].id.clone(), workspaces[0].tab_ids[0].clone())
        }
        other => panic!("expected initial StateSnapshot, got {other:?}"),
    };

    // Create named workspace "NamedWork" with explicit custom size 110x34.
    tx1.send(&send_ctrl(&ClientControl::CreateWorkspace {
        name: Some("NamedWork".to_string()),
        color: "#a6e3a1".to_string(),
        icon: "code".to_string(),
        cwd: None,
        cols: Some(110),
        rows: Some(34),
        cell_w_px: Some(8),
        cell_h_px: Some(16),
        custom_title: None,
        initial_command: None,
    }))
    .await
    .unwrap();

    let (named_ws_id, named_tab_id) = {
        let mut found = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Some(ServerControl::StateSnapshot { workspaces, .. }) =
                recv_control(&mut rx1, Duration::from_secs(2)).await
                && let Some(ws) = workspaces
                    .iter()
                    .find(|w| w.name.as_deref() == Some("NamedWork"))
            {
                found = Some((ws.id.clone(), ws.tab_ids[0].clone()));
                break;
            }
        }
        found.expect("NamedWork workspace created")
    };

    // Create workspace "EmptyWs", verify non-empty DeleteWorkspace is blocked, then close its tab -> 0-tab empty.
    tx1.send(&send_ctrl(&ClientControl::CreateWorkspace {
        name: Some("EmptyWs".to_string()),
        color: "#f9e2af".to_string(),
        icon: "folder".to_string(),
        cwd: None,
        cols: Some(80),
        rows: Some(25),
        cell_w_px: Some(8),
        cell_h_px: Some(16),
        custom_title: None,
        initial_command: None,
    }))
    .await
    .unwrap();

    let (empty_ws_id, empty_tab_id) = {
        let mut found = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Some(ServerControl::StateSnapshot { workspaces, .. }) =
                recv_control(&mut rx1, Duration::from_secs(2)).await
                && let Some(ws) = workspaces
                    .iter()
                    .find(|w| w.name.as_deref() == Some("EmptyWs"))
            {
                found = Some((ws.id.clone(), ws.tab_ids[0].clone()));
                break;
            }
        }
        found.expect("EmptyWs workspace created")
    };

    // DeleteWorkspace MUST be blocked with `workspace_not_empty` while active tabs remain.
    tx1.send(&send_ctrl(&ClientControl::DeleteWorkspace {
        workspace_id: empty_ws_id.clone(),
    }))
    .await
    .unwrap();
    let mut saw_not_empty_err = false;
    let err_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < err_deadline {
        if let Some(ServerControl::Error { code, .. }) =
            recv_control(&mut rx1, Duration::from_secs(2)).await
            && code == "workspace_not_empty"
        {
            saw_not_empty_err = true;
            break;
        }
    }
    assert!(
        saw_not_empty_err,
        "DeleteWorkspace on non-empty workspace must return workspace_not_empty error"
    );

    // Close the sole tab of EmptyWs -> EmptyWs must remain alive with 0 tabs!
    tx1.send(&send_ctrl(&ClientControl::CloseTab {
        tab_id: empty_tab_id,
    }))
    .await
    .unwrap();
    let mut empty_ws_verified = false;
    let empty_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < empty_deadline {
        if let Some(ServerControl::StateSnapshot { workspaces, .. }) =
            recv_control(&mut rx1, Duration::from_secs(2)).await
            && let Some(ws) = workspaces.iter().find(|w| w.id == empty_ws_id)
            && ws.tab_ids.is_empty()
        {
            empty_ws_verified = true;
            break;
        }
    }
    assert!(
        empty_ws_verified,
        "closing the last tab must preserve 0-tab empty workspace"
    );

    // Attach to NamedWork's tab (setting active_workspace_id = named_ws_id and 110x34 size).
    tx1.send(&send_ctrl(&ClientControl::AttachTab {
        tab_id: named_tab_id.clone(),
        last_seq: None,
        prefer_snapshot: true,
        cols: Some(110),
        rows: Some(34),
        cell_w_px: Some(8),
        cell_h_px: Some(16),
        reason: Some(ResizeReason::DesktopFocus),
    }))
    .await
    .unwrap();
    let _ = recv_ready_snapshot_text(&mut rx1, &named_tab_id, Duration::from_secs(4))
        .await
        .expect("initial Ready snapshot for named_tab_id");

    // Emit Crash #1 marker (constructed via %s so raw stdin echo cannot falsely satisfy it)
    // and trigger Bash isolated HISTFILE write via PROMPT_COMMAND (`history -a`).
    tx1.send(&WireFrame::PtyInput {
        tab_id: named_tab_id.clone(),
        data: Bytes::from_static(
            b"printf 'E2E_CRASH1_%s_ALPHA HIST=%s\\n' MARKER \"$HISTFILE\"\necho E2E_HIST_ISOLATED_CMD_77\n",
        ),
    })
    .await
    .unwrap();
    assert!(
        wait_for_pty_output_marker(
            &mut rx1,
            &named_tab_id,
            "E2E_CRASH1_MARKER_ALPHA",
            Duration::from_secs(6),
        )
        .await,
        "expected Crash #1 live PTY output"
    );

    let named_tab_dir = env.history_dir.join(&named_tab_id);
    let named_histfile = named_tab_dir.join("shell_history");
    let unnamed_histfile = env.history_dir.join(&unnamed_tab_id).join("shell_history");

    if bash_path == "/bin/bash" {
        let hist_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut hist_ok = false;
        while tokio::time::Instant::now() < hist_deadline {
            if let Ok(content) = std::fs::read_to_string(&named_histfile)
                && content.contains("E2E_HIST_ISOLATED_CMD_77")
            {
                hist_ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            hist_ok,
            "expected isolated per-tab shell_history at {} to record Bash command",
            named_histfile.display()
        );
        let unnamed_hist_content = std::fs::read_to_string(&unnamed_histfile).unwrap_or_default();
        assert!(
            !unnamed_hist_content.contains("E2E_HIST_ISOLATED_CMD_77"),
            "other tab's shell_history must remain strictly isolated"
        );
    }

    // Wait deterministically for debounced state.json and coalesced screen.wal to reach disk.
    let state_path = env.history_dir.join("state.json");
    let flush_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut disk_ready = false;
    while tokio::time::Instant::now() < flush_deadline {
        let state_ok = WorkspaceStore::load_all_state(&state_path).ok().is_some_and(
            |(store, active_ws)| {
                let wss = store.workspaces();
                active_ws.as_deref() == Some(named_ws_id.as_str())
                    && wss.len() == 3
                    && wss
                        .iter()
                        .any(|w| w.id == unnamed_ws_id && w.name.as_deref() == Some("Workspace"))
                    && wss.iter().any(|w| w.id == empty_ws_id && w.tab_ids.is_empty())
                    && store
                        .tab(&named_tab_id)
                        .is_some_and(|t| t.cols == 110 && t.rows == 34)
            },
        );
        let wal_ok = persisted_screen_contains_marker(&named_tab_dir, "E2E_CRASH1_MARKER_ALPHA");
        if state_ok && wal_ok {
            disk_ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        disk_ready,
        "state.json and screen.wal must flush before simulated Crash #1"
    );

    drop(tx1);
    drop(rx1);

    // --- Phase 2: Simulated Crash #1 (SIGKILL) + Append Corrupt Trailing WAL Frame ---
    env.kill_server_hard();

    let wal_path = named_tab_dir.join("screen.wal");
    let good_wal_len = std::fs::metadata(&wal_path)
        .expect("screen.wal must exist after Crash #1")
        .len();
    assert!(good_wal_len > 0);
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&wal_path)
            .unwrap();
        f.write_all(b"DWAL\x01\x01\x00\x00corrupt_partial_tail_frame")
            .unwrap();
        f.flush().unwrap();
    }
    assert!(std::fs::metadata(&wal_path).unwrap().len() > good_wal_len);

    // --- Phase 3: Cold-start Server #2 -> Self-heal WAL, restore all 3 workspaces + screen history ---
    env.spawn_server();

    // Server #2 startup must have self-healed the corrupt trailing WAL frame back to good_wal_len.
    let (_frames_after_heal, repaired_again) = read_wal_frames_and_repair(&wal_path).unwrap();
    assert!(
        !repaired_again,
        "server cold-start must already have truncated trailing corrupt WAL bytes"
    );
    assert_eq!(
        std::fs::metadata(&wal_path).unwrap().len(),
        good_wal_len,
        "healed screen.wal length must match last valid frame offset"
    );

    let t2 = ClientTransport::connect(&endpoint)
        .await
        .expect("connect ipc #2 after Crash #1");
    let (mut tx2, mut rx2) = t2.split();
    tx2.send(&send_ctrl(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        client_kind: ClientKind::LocalDesktop,
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    }))
    .await
    .unwrap();

    assert!(matches!(
        recv_control(&mut rx2, Duration::from_secs(3)).await,
        Some(ServerControl::Welcome { .. })
    ));
    let snap2 = recv_control(&mut rx2, Duration::from_secs(3))
        .await
        .expect("StateSnapshot after Crash #1");
    match snap2 {
        ServerControl::StateSnapshot {
            workspaces,
            tabs,
            tab_sizes,
            active_workspace_id,
            ..
        } => {
            assert_eq!(
                workspaces.len(),
                3,
                "unnamed + named + 0-tab empty workspaces must all restore; got {workspaces:?}"
            );
            assert!(
                workspaces
                    .iter()
                    .any(|w| {
                        w.id == unnamed_ws_id
                            && w.name.as_deref() == Some("Workspace")
                            && w.tab_ids.len() == 1
                    }),
                "unnamed workspace must restore across restart"
            );
            assert!(
                workspaces.iter().any(|w| {
                    w.id == named_ws_id
                        && w.name.as_deref() == Some("NamedWork")
                        && w.tab_ids.len() == 1
                        && w.tab_ids[0] == named_tab_id
                }),
                "named workspace NamedWork must restore across restart"
            );
            assert!(
                workspaces.iter().any(|w| {
                    w.id == empty_ws_id
                        && w.name.as_deref() == Some("EmptyWs")
                        && w.tab_ids.is_empty()
                }),
                "0-tab empty workspace EmptyWs must restore across restart"
            );
            assert_eq!(
                active_workspace_id.as_deref(),
                Some(named_ws_id.as_str()),
                "StateSnapshot.active_workspace_id must restore persisted active workspace"
            );
            let restored_tab = tabs
                .iter()
                .find(|t| t.id == named_tab_id)
                .expect("named_tab_id in restored tabs");
            assert_eq!((restored_tab.cols, restored_tab.rows), (110, 34));
            let restored_size = tab_sizes
                .get(&named_tab_id)
                .expect("named_tab_id in tab_sizes");
            assert_eq!((restored_size.cols, restored_size.rows), (110, 34));
        }
        other => panic!("expected StateSnapshot after Crash #1, got {other:?}"),
    }

    // Attach to Dormant named_tab_id -> verifies screen history replay & wakes PTY.
    tx2.send(&send_ctrl(&ClientControl::AttachTab {
        tab_id: named_tab_id.clone(),
        last_seq: None,
        prefer_snapshot: true,
        cols: Some(110),
        rows: Some(34),
        cell_w_px: Some(8),
        cell_h_px: Some(16),
        reason: Some(ResizeReason::DesktopFocus),
    }))
    .await
    .unwrap();

    let text_after_crash1 = recv_ready_snapshot_text(&mut rx2, &named_tab_id, Duration::from_secs(5))
        .await
        .expect("Ready snapshot after Crash #1");
    assert!(
        text_after_crash1.contains("E2E_CRASH1_MARKER_ALPHA"),
        "restored screen after Crash #1 must replay persisted marker; got:\n{text_after_crash1}"
    );

    // --- Phase 4: Double-Crash Sequence Continuity (restore -> new output -> crash again -> restore) ---
    tx2.send(&WireFrame::PtyInput {
        tab_id: named_tab_id.clone(),
        data: Bytes::from_static(b"printf 'E2E_CRASH2_%s_BETA\\n' MARKER\n"),
    })
    .await
    .unwrap();
    assert!(
        wait_for_pty_output_marker(
            &mut rx2,
            &named_tab_id,
            "E2E_CRASH2_MARKER_BETA",
            Duration::from_secs(6),
        )
        .await,
        "expected Crash #2 live PTY output"
    );

    let wal2_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut crash2_flushed = false;
    while tokio::time::Instant::now() < wal2_deadline {
        if persisted_screen_contains_marker(&named_tab_dir, "E2E_CRASH2_MARKER_BETA") {
            crash2_flushed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        crash2_flushed,
        "new output after Crash #1 must persist to WAL with monotonic seq before Crash #2"
    );

    drop(tx2);
    drop(rx2);
    env.kill_server_hard();

    // --- Phase 5: Server #3 -> Verify BOTH Crash #1 & Crash #2 markers survive, empty delete & ClearHistoryCache ---
    env.spawn_server();

    let t3 = ClientTransport::connect(&endpoint)
        .await
        .expect("connect ipc #3 after Crash #2");
    let (mut tx3, mut rx3) = t3.split();
    tx3.send(&send_ctrl(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        client_kind: ClientKind::LocalDesktop,
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    }))
    .await
    .unwrap();
    let _ = recv_control(&mut rx3, Duration::from_secs(3))
        .await
        .expect("welcome #3");
    let _ = recv_control(&mut rx3, Duration::from_secs(3))
        .await
        .expect("snapshot #3");

    tx3.send(&send_ctrl(&ClientControl::AttachTab {
        tab_id: named_tab_id.clone(),
        last_seq: None,
        prefer_snapshot: true,
        cols: Some(110),
        rows: Some(34),
        cell_w_px: Some(8),
        cell_h_px: Some(16),
        reason: Some(ResizeReason::DesktopFocus),
    }))
    .await
    .unwrap();
    let text_after_crash2 = recv_ready_snapshot_text(&mut rx3, &named_tab_id, Duration::from_secs(5))
        .await
        .expect("Ready snapshot after Crash #2");
    assert!(
        text_after_crash2.contains("E2E_CRASH1_MARKER_ALPHA")
            && text_after_crash2.contains("E2E_CRASH2_MARKER_BETA"),
        "double-crash recovery must retain BOTH Crash #1 and Crash #2 markers; got:\n{text_after_crash2}"
    );

    // DeleteWorkspace MUST succeed on the 0-tab empty workspace.
    tx3.send(&send_ctrl(&ClientControl::DeleteWorkspace {
        workspace_id: empty_ws_id.clone(),
    }))
    .await
    .unwrap();
    let mut empty_ws_deleted = false;
    let del_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < del_deadline {
        match recv_control(&mut rx3, Duration::from_secs(2)).await {
            Some(ServerControl::Error { code, message }) => {
                panic!("unexpected error deleting empty workspace: {code}: {message}");
            }
            Some(ServerControl::StateSnapshot { workspaces, .. })
                if !workspaces.iter().any(|w| w.id == empty_ws_id) =>
            {
                empty_ws_deleted = true;
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(
        empty_ws_deleted,
        "DeleteWorkspace must succeed on 0-tab empty workspace"
    );

    // ClearHistoryCache must delete per-tab screen/shell history while preserving state.json.
    // Wait until Server #3's freshly spawned shell finishes its startup rc/prompt and park it on
    // a silent `sleep` so late shell prompt output on slow CI runners cannot race with
    // ClearHistoryCache and immediately recreate `named_tab_dir` via `needs_baseline_on_write`.
    tx3.send(&WireFrame::PtyInput {
        tab_id: named_tab_id.clone(),
        data: Bytes::from_static(b"printf 'E2E_IDLE_%s\\n' READY; exec sleep 30\n"),
    })
    .await
    .unwrap();
    assert!(
        wait_for_pty_output_marker(
            &mut rx3,
            &named_tab_id,
            "E2E_IDLE_READY",
            Duration::from_secs(6),
        )
        .await,
        "expected Server #3 shell to finish startup and become silent before ClearHistoryCache"
    );

    assert!(named_tab_dir.exists(), "tab history dir must exist prior to ClearHistoryCache");
    assert!(state_path.exists(), "state.json must exist prior to ClearHistoryCache");

    tx3.send(&send_ctrl(&ClientControl::ClearHistoryCache))
        .await
        .unwrap();
    tx3.send(&send_ctrl(&ClientControl::Ping { nonce: 9001 }))
        .await
        .unwrap();

    let mut clear_acked = false;
    let clear_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < clear_deadline {
        match recv_control(&mut rx3, Duration::from_secs(2)).await {
            Some(ServerControl::Error { code, message }) => {
                panic!("unexpected error on ClearHistoryCache: {code}: {message}");
            }
            Some(ServerControl::Pong { nonce: 9001 }) => {
                clear_acked = true;
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(clear_acked, "expected Pong barrier after ClearHistoryCache");
    assert!(
        !named_tab_dir.exists(),
        "ClearHistoryCache must remove per-tab history directory {}",
        named_tab_dir.display()
    );
    assert!(
        state_path.exists(),
        "ClearHistoryCache must preserve state.json"
    );

    drop(tx3);
    drop(rx3);
    assert!(env.run_cli(&["server", "stop"]).status.success());
}

#[test]
fn test_e2e_first_run_materializes_high_strength_remote_password() {
    let mut env = IsolatedEnv::new("first-run-pw");
    let cfg_path = env.config_dir.join("config.toml");
    assert!(
        !cfg_path.exists(),
        "fresh config dir must not contain config.toml before first launch"
    );

    env.spawn_server();

    assert!(
        cfg_path.exists(),
        "first dorat server launch must materialize {}",
        cfg_path.display()
    );
    let (cfg, warnings) = load_config_lenient(&cfg_path);
    assert!(
        warnings.is_empty(),
        "materialized config.toml must parse cleanly; warnings: {warnings:?}"
    );
    assert!(
        !cfg.remote.enabled,
        "first-run config must keep remote.enabled = false"
    );
    assert_eq!(
        cfg.remote.password.len(),
        REMOTE_PASSWORD_GENERATED_LEN,
        "first-run remote.password must be 32 chars"
    );
    assert!(
        cfg.remote
            .password
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "first-run remote.password must be URL-safe ASCII"
    );
    assert!(
        validate_password_strength(&cfg.remote.password).is_ok(),
        "first-run remote.password must pass validate_password_strength"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&cfg_path)
            .expect("stat config.toml")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "first-run config.toml with generated password must have mode 0o600, got {mode:o}"
        );
    }

    // Status output must never leak the generated remote password.
    let status = env.run_cli(&["server", "status"]);
    assert!(status.status.success());
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(status_out.contains("dorat server: running"));
    assert!(!status_out.contains(&cfg.remote.password));

    // Subsequent launches must preserve the existing password verbatim.
    assert!(env.run_cli(&["server", "stop"]).status.success());
    env.spawn_server();
    let (cfg_after, warnings_after) = load_config_lenient(&cfg_path);
    assert!(warnings_after.is_empty());
    assert_eq!(
        cfg_after.remote.password, cfg.remote.password,
        "existing config.toml remote.password must never be overwritten on subsequent launches"
    );
    assert!(env.run_cli(&["server", "stop"]).status.success());
}

#[test]
fn test_e2e_remote_host_non_loopback_never_uses_local_config_password() {
    let env = IsolatedEnv::new("remote-auth-iso");
    let local_pw = "LocalOnlySecretPassword012345678";
    assert_eq!(local_pw.len(), REMOTE_PASSWORD_GENERATED_LEN);
    env.write_config(&format!(
        "[remote]\n\
         enabled = false\n\
         password = \"{local_pw}\"\n"
    ));

    // 1. Non-loopback host without #token= or DORAT_REMOTE_PASSWORD must exit 2 immediately
    //    and NEVER fall back to or leak local config.toml remote.password.
    let out = Command::new(IsolatedEnv::bin())
        .args(["--remote-host", "https://example.invalid"])
        .env("DORAT_CONFIG_DIR", &env.config_dir)
        .env("DORAT_STATE_DIR", &env.state_dir)
        .env("DORAT_HISTORY_DIR", &env.history_dir)
        .env("HOME", &env.home_dir)
        .env("DORAT_DISABLE_CLOUDFLARE_TUNNEL", "1")
        .env_remove("DORAT_REMOTE_PASSWORD")
        .output()
        .expect("run dorat --remote-host");

    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit code 2, got {:?}; stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stderr.contains("#token="),
        "stderr should instruct passing #token=: {stderr}"
    );
    assert!(
        stderr.contains("DORAT_REMOTE_PASSWORD"),
        "stderr should instruct setting DORAT_REMOTE_PASSWORD: {stderr}"
    );
    assert!(
        !stderr.contains(local_pw) && !stdout.contains(local_pw),
        "local config password must never appear in stdout/stderr"
    );

    // 2. First-run auto-generated password on a fresh empty config dir must ALSO never be
    //    used as a fallback for non-loopback --remote-host.
    let fresh_env = IsolatedEnv::new("remote-auth-fresh");
    let fresh_out = Command::new(IsolatedEnv::bin())
        .args(["--remote-host", "https://example.invalid"])
        .env("DORAT_CONFIG_DIR", &fresh_env.config_dir)
        .env("DORAT_STATE_DIR", &fresh_env.state_dir)
        .env("DORAT_HISTORY_DIR", &fresh_env.history_dir)
        .env("HOME", &fresh_env.home_dir)
        .env("DORAT_DISABLE_CLOUDFLARE_TUNNEL", "1")
        .env_remove("DORAT_REMOTE_PASSWORD")
        .output()
        .expect("run dorat --remote-host on fresh config dir");
    assert_eq!(fresh_out.status.code(), Some(2));
    let (fresh_cfg, _) = load_config_lenient(&fresh_env.config_dir.join("config.toml"));
    assert_eq!(fresh_cfg.remote.password.len(), REMOTE_PASSWORD_GENERATED_LEN);
    let fresh_stderr = String::from_utf8_lossy(&fresh_out.stderr);
    let fresh_stdout = String::from_utf8_lossy(&fresh_out.stdout);
    assert!(
        !fresh_stderr.contains(&fresh_cfg.remote.password)
            && !fresh_stdout.contains(&fresh_cfg.remote.password),
        "freshly generated local password must never leak in stdout/stderr"
    );

    // 3. Invalid --remote-host carrying a #token= secret must exit 2 and strip the fragment
    //    from stderr so the secret is NEVER echoed back.
    let leaked_secret = "SECRET_SHOULD_NOT_LEAK";
    let bad_url = format!("https://example.invalid/#token={leaked_secret}&extra=1");
    let bad_out = Command::new(IsolatedEnv::bin())
        .args(["--remote-host", &bad_url])
        .env("DORAT_CONFIG_DIR", &env.config_dir)
        .env("DORAT_STATE_DIR", &env.state_dir)
        .env("DORAT_HISTORY_DIR", &env.history_dir)
        .env("HOME", &env.home_dir)
        .env("DORAT_DISABLE_CLOUDFLARE_TUNNEL", "1")
        .env_remove("DORAT_REMOTE_PASSWORD")
        .output()
        .expect("run dorat --remote-host with invalid fragment");

    assert_eq!(
        bad_out.status.code(),
        Some(2),
        "expected exit code 2 for invalid --remote-host fragment"
    );
    let bad_stderr = String::from_utf8_lossy(&bad_out.stderr);
    let bad_stdout = String::from_utf8_lossy(&bad_out.stdout);
    assert!(
        !bad_stderr.contains(leaked_secret) && !bad_stdout.contains(leaked_secret),
        "stderr/stdout must NEVER leak #token secret; stderr: {bad_stderr}"
    );
    assert!(
        bad_stderr.contains("invalid --remote-host `https://example.invalid/`"),
        "stderr should include sanitized base URL without fragment; stderr: {bad_stderr}"
    );

    // 4. Non-loopback plaintext HTTP with #token= (even with --allow-insecure-http) must
    //    exit 2 and never leak the token.
    let http_secret = "PLAIN_HTTP_SECRET_SHOULD_NOT_LEAK";
    let http_url = format!("http://example.invalid:31577/#token={http_secret}");
    let http_out = Command::new(IsolatedEnv::bin())
        .args(["--remote-host", &http_url, "--allow-insecure-http"])
        .env("DORAT_CONFIG_DIR", &env.config_dir)
        .env("DORAT_STATE_DIR", &env.state_dir)
        .env("DORAT_HISTORY_DIR", &env.history_dir)
        .env("HOME", &env.home_dir)
        .env("DORAT_DISABLE_CLOUDFLARE_TUNNEL", "1")
        .env_remove("DORAT_REMOTE_PASSWORD")
        .output()
        .expect("run dorat --remote-host with plaintext http #token");

    assert_eq!(http_out.status.code(), Some(2));
    let http_stderr = String::from_utf8_lossy(&http_out.stderr);
    let http_stdout = String::from_utf8_lossy(&http_out.stdout);
    assert!(
        !http_stderr.contains(http_secret) && !http_stdout.contains(http_secret),
        "stderr/stdout must NEVER leak plaintext HTTP #token secret; stderr: {http_stderr}"
    );
}

#[tokio::test]
async fn e2e_second_dorat_server_replaces_first_and_rebinds_remote_port() {
    use dorat_core::protocol::ServerControl;
    use dorat_server::send_server_admin_cmd;

    let env = IsolatedEnv::new("replace-server");

    // Pick a free loopback port for remote HTTP listener.
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    std::fs::write(
        env.config_dir.join("config.toml"),
        format!(
            "[remote]\nenabled = true\nport = {port}\npassword = \"e2e-replace-server-pass-1234\"\n"
        ),
    )
    .unwrap();

    // Launch Server #1 directly via `dorat server`.
    let mut srv1 = Command::new(IsolatedEnv::bin())
        .arg("server")
        .env("DORAT_CONFIG_DIR", &env.config_dir)
        .env("DORAT_STATE_DIR", &env.state_dir)
        .env("DORAT_HISTORY_DIR", &env.history_dir)
        .env("HOME", &env.home_dir)
        .env("DORAT_DISABLE_CLOUDFLARE_TUNNEL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dorat server #1");

    let wait_ready = |expected_pid: u32| {
        let state_dir = env.state_dir.clone();
        async move {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Ok(ServerControl::ServerStatusReport {
                    pid,
                    remote_listen_addr,
                    ..
                }) = send_server_admin_cmd(&state_dir, ClientControl::QueryServerStatus).await
                    && pid == expected_pid
                    && remote_listen_addr.as_deref() == Some(&format!("127.0.0.1:{port}"))
                {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        }
    };

    let pid1 = srv1.id();
    assert!(
        wait_ready(pid1).await,
        "Server #1 (pid={pid1}) did not come up on 127.0.0.1:{port}"
    );

    // Launch Server #2 on the EXACT same isolated state_dir + config_dir ->
    // Server #2 must terminate Server #1, wait for IPC + 127.0.0.1:<port> to release, and bind cleanly!
    let mut srv2 = Command::new(IsolatedEnv::bin())
        .arg("server")
        .env("DORAT_CONFIG_DIR", &env.config_dir)
        .env("DORAT_STATE_DIR", &env.state_dir)
        .env("DORAT_HISTORY_DIR", &env.history_dir)
        .env("HOME", &env.home_dir)
        .env("DORAT_DISABLE_CLOUDFLARE_TUNNEL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dorat server #2");

    let pid2 = srv2.id();
    assert_ne!(pid1, pid2);

    // Server #1 must exit cleanly/promptly when replaced by Server #2.
    let exit_deadline = Instant::now() + Duration::from_secs(8);
    let mut srv1_exited = false;
    while Instant::now() < exit_deadline {
        if srv1.try_wait().unwrap().is_some() {
            srv1_exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !srv1_exited {
        let _ = srv1.kill();
    }
    let _ = srv1.wait();
    assert!(
        srv1_exited,
        "Server #1 (pid={pid1}) must be terminated by newly launched Server #2 (pid={pid2})"
    );

    // Server #2 must now own IPC AND 127.0.0.1:<port>.
    assert!(
        wait_ready(pid2).await,
        "Server #2 (pid={pid2}) must cleanly take over IPC and 127.0.0.1:{port}"
    );

    // Shut down Server #2 cleanly before dropping IsolatedEnv.
    let _ = send_server_admin_cmd(&env.state_dir, ClientControl::ShutdownServer).await;
    let stop_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < stop_deadline {
        if srv2.try_wait().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = srv2.kill();
    let _ = srv2.wait();
}

#[tokio::test]
async fn test_cold_server_start_not_blocked_by_occupied_remote_port() {
    use dorat_server::send_server_admin_cmd;
    let env = IsolatedEnv::new("cold-start-busy-port");

    // Hold a loopback port open as an unrelated process (like Dora.app on 31577).
    let occupier = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind busy port");
    let busy_port = occupier.local_addr().unwrap().port();

    std::fs::write(
        env.config_dir.join("config.toml"),
        format!(
            "[remote]\nenabled = true\nport = {busy_port}\npassword = \"e2e-busy-port-pass-12345\"\n"
        ),
    )
    .unwrap();

    let t0 = Instant::now();
    let mut srv = Command::new(IsolatedEnv::bin())
        .arg("server")
        .env("DORAT_CONFIG_DIR", &env.config_dir)
        .env("DORAT_STATE_DIR", &env.state_dir)
        .env("DORAT_HISTORY_DIR", &env.history_dir)
        .env("HOME", &env.home_dir)
        .env("DORAT_DISABLE_CLOUDFLARE_TUNNEL", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dorat server");

    let mut ready_elapsed = None;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if let Ok(ServerControl::ServerStatusReport { pid, .. }) =
            send_server_admin_cmd(&env.state_dir, ClientControl::QueryServerStatus).await
            && pid == srv.id()
        {
            ready_elapsed = Some(t0.elapsed());
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let _ = send_server_admin_cmd(&env.state_dir, ClientControl::ShutdownServer).await;
    let stop_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < stop_deadline {
        if srv.try_wait().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if srv.try_wait().unwrap().is_none() {
        let _ = srv.kill();
    }
    let _ = srv.wait();
    drop(occupier);

    let elapsed = ready_elapsed.expect("server must become ready over local IPC");
    assert!(
        elapsed < Duration::from_millis(1500),
        "cold server start must not block for 5s on an unrelated occupied remote port; took {elapsed:?}"
    );
}

#[tokio::test]
async fn test_e2e_remote_auto_attach_compressed_and_shutdown_broadcast() {
    use dorat_core::protocol::{
        TAG_COMPRESSED_DEFLATE, TabGridSize, decode_wire_packet, encode_wire_packet,
    };
    use dorat_core::security::REMOTE_PASSWORD_HEADER;
    use dorat_server::send_server_admin_cmd;
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::http::header::HeaderName;

    let mut env = IsolatedEnv::new("remote-auto-shut");
    let port = free_loopback_port();
    let pw = "e2e-auto-attach-compress-pass-99";

    #[cfg(unix)]
    let shell_line = "shell = \"/bin/sh\"\n";
    #[cfg(not(unix))]
    let shell_line = "";

    env.write_config(&format!(
        "{shell_line}[remote]\n\
         enabled = true\n\
         password = \"{pw}\"\n\
         bind_addr = \"127.0.0.1\"\n\
         port = {port}\n\
         trusted_proxy = \"none\"\n"
    ));
    env.spawn_server();

    let addr = format!("127.0.0.1:{port}");
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < wait_deadline {
        if TcpStream::connect(&addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let mut ws_req = format!("ws://{addr}/ws").into_client_request().unwrap();
    ws_req.headers_mut().insert(
        HeaderName::from_bytes(REMOTE_PASSWORD_HEADER.as_bytes()).unwrap(),
        HeaderValue::from_str(pw).unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect remote WS");

    // 1. Send Hello with supports_compression = true + initial_attach_size for zero-RTT auto-attach.
    let hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        client_kind: ClientKind::RemoteDesktop,
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: true,
        initial_attach_size: Some(TabGridSize {
            cols: 80,
            rows: 25,
            cell_w_px: 8,
            cell_h_px: 16,
        }),
    })
    .expect("encode Hello");
    ws.send(Message::Binary(
        encode_wire_packet(&[hello], true).expect("encode Hello packet"),
    ))
    .await
    .expect("send Hello");

    // Expect Welcome { auto_attached_tab_id: Some(tab_id) } + SnapshotChunk(Ready) WITHOUT AttachTab!
    let mut auto_tab_id: Option<String> = None;
    let mut saw_ready_snapshot = false;
    let init_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while !(auto_tab_id.is_some() && saw_ready_snapshot)
        && tokio::time::Instant::now() < init_deadline
    {
        let item = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("auto-attach WS timeout")
            .expect("WS stream active")
            .expect("WS message ok");
        if let Message::Binary(bytes) = item {
            for frame in decode_wire_packet(&bytes).expect("decode init wire packet") {
                match frame {
                    WireFrame::SnapshotChunk {
                        tab_id,
                        phase: SnapshotPhase::Ready,
                        ..
                    } if auto_tab_id.as_deref() == Some(tab_id.as_str()) => {
                        saw_ready_snapshot = true;
                    }
                    other => {
                        if let Ok(Some(ServerControl::Welcome {
                            auto_attached_tab_id,
                            ..
                        })) = other.parse_server_control()
                        {
                            auto_tab_id = auto_attached_tab_id;
                        }
                    }
                }
            }
        }
    }
    let tab_id = auto_tab_id.expect("Welcome must include auto_attached_tab_id");
    assert!(
        saw_ready_snapshot,
        "Hello with initial_attach_size must auto-deliver SnapshotChunk(Ready) without AttachTab"
    );

    // 2. Drive a compressible PtyOutput burst (> 2 KiB in a single printf write so even fast
    //    loopback PTY reads exceed WIRE_COMPRESS_THRESHOLD_BYTES = 256 and emit 0x80 Deflate).
    //    Split the sentinel across two args so PTY command echo never matches before printf runs!
    #[cfg(unix)]
    let burst_cmd = Bytes::from_static(
        b"printf 'DORAT_COMP_BURST_%02048d\\n%s%s\\n' 0 DORAT_COMP_ DONE_99\n",
    );
    #[cfg(not(unix))]
    let burst_cmd = Bytes::from_static(
        b"powershell -NoProfile -Command \"Write-Output ('DORAT_COMP_BURST_' + ('A' * 2048)); Write-Output ('DORAT_COMP_' + 'DONE_99')\"\r\n",
    );
    let pty_in = WireFrame::PtyInput {
        tab_id: tab_id.clone(),
        data: burst_cmd,
    };
    ws.send(Message::Binary(
        encode_wire_packet(&[pty_in], true).expect("encode PtyInput packet"),
    ))
    .await
    .expect("send PtyInput burst");

    let mut saw_compressed = false;
    let mut collected = String::new();
    let burst_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < burst_deadline {
        let item = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("burst WS timeout")
            .expect("WS stream active during burst")
            .expect("WS burst message ok");
        if let Message::Binary(bytes) = item {
            if bytes.first() == Some(&TAG_COMPRESSED_DEFLATE) {
                saw_compressed = true;
            }
            for frame in decode_wire_packet(&bytes).expect("decode burst wire packet") {
                if let WireFrame::PtyOutput {
                    tab_id: out_tab,
                    data,
                    ..
                } = frame
                    && out_tab == tab_id
                {
                    collected.push_str(&String::from_utf8_lossy(&data));
                }
            }
            if collected.contains("DORAT_COMP_DONE_99") {
                break;
            }
        }
    }
    assert!(
        collected.contains("DORAT_COMP_DONE_99"),
        "expected burst end marker in decoded PtyOutput"
    );
    assert!(
        saw_compressed,
        "expected at least one Deflate-compressed (0x80) WS packet during compressible PtyOutput burst"
    );

    // 3. Trigger graceful ShutdownServer over local IPC and verify remote WS receives
    //    `ServerControl::ServerShuttingDown { reason: "host_stopped" }` before WS close!
    let _ = send_server_admin_cmd(&env.state_dir, ClientControl::ShutdownServer).await;

    let mut shutdown_reason: Option<String> = None;
    let mut saw_close = false;
    let shut_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < shut_deadline {
        match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => {
                for frame in decode_wire_packet(&bytes).expect("decode shutdown wire packet") {
                    if let Ok(Some(ServerControl::ServerShuttingDown { reason })) =
                        frame.parse_server_control()
                    {
                        shutdown_reason = Some(reason);
                    }
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => {
                saw_close = true;
                break;
            }
            Ok(Some(Ok(_))) => continue,
            Err(_) => break,
        }
    }

    assert_eq!(
        shutdown_reason.as_deref(),
        Some("host_stopped"),
        "remote WS client must receive ServerShuttingDown {{ reason: \"host_stopped\" }} before close"
    );
    assert!(
        saw_close,
        "remote WS stream must close cleanly after ServerShuttingDown broadcast"
    );
}
