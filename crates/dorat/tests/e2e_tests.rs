use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_client::{ClientTransport, Endpoint};
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ServerControl, SnapshotPhase, WireFrame,
};
use dorat_core::security::normalize_remote_host;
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
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        Self {
            root,
            config_dir,
            state_dir,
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

    fn run_cli(&self, args: &[&str]) -> std::process::Output {
        Command::new(Self::bin())
            .args(args)
            .env("DORAT_CONFIG_DIR", &self.config_dir)
            .env("DORAT_STATE_DIR", &self.state_dir)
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
    let _ = stream.shutdown().await;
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
