use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use bytes::Bytes;
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, RemoteTunnelState, ServerControl, WireFrame,
    decode_frame, try_encode_frame,
};
use dorat_core::security::{AuthResult, PER_IP_MAX_FAILS, REMOTE_PASSWORD_HEADER};
use dorat_server::{
    ClientOutbound, RemoteAccessSpec, ServerManager, ServerOpts, ServerTunnelOrigin,
};
use dorat_tunnel::TunnelOrigin;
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
        let _ = std::fs::remove_dir_all(&self.path);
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

#[tokio::test]
async fn test_remote_client_cannot_see_tunnel_status_or_retry() {
    let mgr = ServerManager::new(TempDirGuard::new("remote-isolation").opts(true, false))
        .expect("ServerManager::new");

    // Bind local HTTP listener on ephemeral port via the real coordinator (offline: tunnel disabled).
    let real_listen_addr = mgr
        .remote_access()
        .reconcile(RemoteAccessSpec {
            enabled: true,
            port: 0,
            password: "strong-isolation-password-1234".to_string(),
        })
        .await
        .expect("reconcile remote access")
        .listen_addr
        .expect("local HTTP listen addr populated");

    let (local_id, mut local_out) = mgr.register_client(true, None);
    let (remote_id, mut remote_out) = mgr.register_client(false, Some("sess-remote-1".to_string()));
    complete_hello(&mgr, local_id, ClientKind::LocalDesktop, &mut local_out).await;
    complete_hello(&mgr, remote_id, ClientKind::Web, &mut remote_out).await;

    // QueryServerStatus: local gets real listen addr; remote gets scrubbed zero-leak fields.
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
                remote_tunnel: RemoteTunnelState::Disabled,
                ..
            } if addr == &real_listen_addr
        )),
        "local QueryServerStatus must include listen addr; got {local_status:?}"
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
