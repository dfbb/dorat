use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use dorat_core::config::RemoteConfig;
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ResizeReason, ServerControl,
    TAG_COMPRESSED_DEFLATE, TabGridSize, WireFrame, decode_frame, decode_wire_packet,
    encode_wire_packet, read_ipc_frame, try_encode_frame, write_ipc_frame,
};
use dorat_core::security::{
    REMOTE_PASSWORD_HEADER, SESSION_COOKIE_NAME, SecurityError, extract_session_cookie,
};
use dorat_server::web_assets::{
    DORAT_WEB_DIR_ENV, serve_embedded_asset, serve_web_asset_from_dir,
};
use dorat_server::{
    HistoryCursor, HttpError, REMOTE_HISTORY_MAX_CHUNKS, RemoteHistoryPacer, RemoteHttpHandle,
    ServerManager, ServerOpts, ServerTunnelOrigin, SnapshotBudget, create_client_outbound,
    is_local_server_running, run_server_with_manager, select_server_close_frame,
    send_server_admin_cmd, spawn_remote_http,
};
use dorat_tunnel::{TunnelHttpRequest, TunnelOrigin, TunnelWsDecision, TunnelWsRequest};
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

const VALID_PASSWORD: &str = "correct-horse-battery-staple-42";

/// Serializes any test touching `DORAT_WEB_DIR` or reading static assets through `serve_web_asset`.
static WEB_ENV_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let mut rnd = [0u8; 6];
        let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut rnd)
        });
        let name = format!(
            "dorat-http-{label}-{}-{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            rnd[0],
            rnd[1],
            rnd[2],
            rnd[3]
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn opts(&self) -> ServerOpts {
        ServerOpts {
            config_path: self.path.join("config.toml"),
            state_dir: self.path.join("state"),
            history_dir: self.path.join("history"),
            attachment_dir: Some(self.path.join("paste")),
            install_signal_handlers: false,
            watch_config: false,
            enable_remote_http: false,
            enable_cloudflare_tunnel: false,
            ..ServerOpts::default()
        }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct WebDirEnvGuard {
    previous: Option<std::ffi::OsString>,
}

impl WebDirEnvGuard {
    fn set(val: &std::path::Path) -> Self {
        let previous = std::env::var_os(DORAT_WEB_DIR_ENV);
        // SAFETY: callers hold WEB_ENV_LOCK so no concurrent env access occurs across tests.
        unsafe {
            std::env::set_var(DORAT_WEB_DIR_ENV, val);
        }
        Self { previous }
    }

    fn clear() -> Self {
        let previous = std::env::var_os(DORAT_WEB_DIR_ENV);
        // SAFETY: callers hold WEB_ENV_LOCK so no concurrent env access occurs across tests.
        unsafe {
            std::env::remove_var(DORAT_WEB_DIR_ENV);
        }
        Self { previous }
    }
}

impl Drop for WebDirEnvGuard {
    fn drop(&mut self) {
        // SAFETY: callers hold WEB_ENV_LOCK until after this guard drops.
        unsafe {
            match &self.previous {
                Some(v) => std::env::set_var(DORAT_WEB_DIR_ENV, v),
                None => std::env::remove_var(DORAT_WEB_DIR_ENV),
            }
        }
    }
}

fn remote_cfg(password: &str) -> RemoteConfig {
    RemoteConfig {
        enabled: true,
        password: password.to_string(),
        port: 0,
        ..RemoteConfig::default()
    }
}

async fn start_test_server(
    label: &str,
    cfg: RemoteConfig,
) -> (TempDirGuard, Arc<ServerManager>, RemoteHttpHandle) {
    let dir = TempDirGuard::new(label);
    let mgr = ServerManager::new(dir.opts()).expect("ServerManager::new");
    let handle = spawn_remote_http(&cfg, Arc::clone(&mgr))
        .await
        .expect("spawn_remote_http");
    (dir, mgr, handle)
}

async fn send_http(
    addr: SocketAddr,
    method: Method,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: impl Into<Bytes>,
) -> (StatusCode, HeaderMap, Bytes) {
    let stream = TcpStream::connect(addr).await.expect("connect TCP");
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
        .await
        .expect("http1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, addr.to_string());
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
    (status, headers, bytes)
}

async fn send_raw_http_request(addr: SocketAddr, raw_req: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.expect("connect raw TCP");
    stream
        .write_all(raw_req.as_bytes())
        .await
        .expect("write raw request");
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).into_owned()
}

fn extract_cookie_pair_from_set_cookie(headers: &HeaderMap) -> String {
    let set_cookie = headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header")
        .to_str()
        .expect("ASCII Set-Cookie");
    let token = extract_session_cookie(set_cookie).expect("session cookie token in Set-Cookie");
    format!("{SESSION_COOKIE_NAME}={token}")
}

fn build_ws_request(addr: SocketAddr, headers: &[(&str, &str)]) -> http::Request<()> {
    let url = format!("ws://{addr}/ws");
    let mut req = url.into_client_request().expect("build ws request");
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes()).expect("valid header name");
        let val = HeaderValue::from_str(v).expect("valid header value");
        req.headers_mut().insert(name, val);
    }
    req
}

async fn expect_ws_http_status(
    addr: SocketAddr,
    headers: &[(&str, &str)],
    expected_status: StatusCode,
) -> Option<String> {
    let req = build_ws_request(addr, headers);
    match connect_async(req).await {
        Err(WsError::Http(resp)) => {
            assert_eq!(
                resp.status(),
                expected_status,
                "unexpected WS HTTP rejection status"
            );
            resp.headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string)
        }
        other => panic!("expected HTTP {expected_status} rejecting WS upgrade, got {other:?}"),
    }
}

#[tokio::test]
async fn test_http_dual_path_rate_limit_and_origin_enforcement() {
    // 1. Refuse disabled config, weak password (< 12 chars), and non-loopback plaintext bind.
    let dir_policy = TempDirGuard::new("policy");
    let mgr_policy = ServerManager::new(dir_policy.opts()).expect("ServerManager::new");

    let mut disabled_cfg = remote_cfg(VALID_PASSWORD);
    disabled_cfg.enabled = false;
    assert!(matches!(
        spawn_remote_http(&disabled_cfg, Arc::clone(&mgr_policy)).await,
        Err(HttpError::Disabled)
    ));

    let weak_cfg = remote_cfg("short-11chr");
    assert!(matches!(
        spawn_remote_http(&weak_cfg, Arc::clone(&mgr_policy)).await,
        Err(HttpError::Security(SecurityError::PasswordTooShort))
    ));
    mgr_policy.shutdown();

    // 2. Start loopback server (strictly 127.0.0.1, zero proxy trust) to test Origin, login, cookie, WS, logout, X-Remote-Password non-fallback.
    let (_dir1, mgr1, handle1) = start_test_server("main", remote_cfg(VALID_PASSWORD)).await;
    let addr1 = handle1.bound_addr();
    assert_eq!(addr1.ip(), std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    assert_ne!(addr1.port(), 0);
    assert_eq!(handle1.listen_addr(), addr1.to_string());
    let valid_origin = format!("http://{addr1}");

    // 2a. GET /_remote/status unauthenticated -> 200 {"authenticated":false} + Cache-Control: no-store
    let (status, headers, body) = send_http(addr1, Method::GET, "/_remote/status", &[], "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let parsed: serde_json::Value = serde_json::from_slice(&body).expect("status JSON");
    assert_eq!(parsed["authenticated"], false);

    // 2b. Missing, empty, null, and cross-origin Origin on /_remote/login & /_remote/logout -> 403
    let login_body = serde_json::json!({ "password": VALID_PASSWORD }).to_string();
    for bad_headers in [
        vec![("Content-Type", "application/json")],
        vec![("Content-Type", "application/json"), ("Origin", "")],
        vec![("Content-Type", "application/json"), ("Origin", "null")],
        vec![
            ("Content-Type", "application/json"),
            ("Origin", "http://evil.example"),
        ],
        vec![
            ("Content-Type", "application/json"),
            ("Origin", "https://127.0.0.1"),
        ],
    ] {
        let (st, _, _) = send_http(
            addr1,
            Method::POST,
            "/_remote/login",
            &bad_headers,
            login_body.clone(),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "expected 403 for {bad_headers:?}");
    }

    let (st_logout_no_origin, _, _) =
        send_http(addr1, Method::POST, "/_remote/logout", &[], "").await;
    assert_eq!(st_logout_no_origin, StatusCode::FORBIDDEN);

    let (st_logout_cross_origin, _, _) = send_http(
        addr1,
        Method::POST,
        "/_remote/logout",
        &[("Origin", "http://evil.example")],
        "",
    )
    .await;
    assert_eq!(st_logout_cross_origin, StatusCode::FORBIDDEN);

    // 2c. Successful login sets HttpOnly; SameSite=Lax (and NO Secure even if spoofed X-Forwarded-Proto under trusted_proxy=none!)
    let (st_login, hdrs_login, _) = send_http(
        addr1,
        Method::POST,
        "/_remote/login",
        &[
            ("Content-Type", "application/json"),
            ("Origin", &valid_origin),
            ("X-Forwarded-Proto", "https"),
        ],
        login_body.clone(),
    )
    .await;
    assert_eq!(st_login, StatusCode::OK);
    let set_cookie = hdrs_login
        .get(header::SET_COOKIE)
        .expect("Set-Cookie")
        .to_str()
        .unwrap();
    assert!(set_cookie.contains(SESSION_COOKIE_NAME));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(set_cookie.contains("Path=/"));
    assert!(
        !set_cookie.contains("Secure"),
        "trusted_proxy=none must ignore spoofed X-Forwarded-Proto: https: {set_cookie}"
    );
    let cookie_header = extract_cookie_pair_from_set_cookie(&hdrs_login);

    // Status now reports authenticated: true
    let (st_authed, _, body_authed) = send_http(
        addr1,
        Method::GET,
        "/_remote/status",
        &[("Cookie", &cookie_header)],
        "",
    )
    .await;
    assert_eq!(st_authed, StatusCode::OK);
    let authed_json: serde_json::Value = serde_json::from_slice(&body_authed).unwrap();
    assert_eq!(authed_json["authenticated"], true);

    // 2d. Cookie WS upgrade rejects missing or cross-origin Origin with 403
    expect_ws_http_status(addr1, &[("Cookie", &cookie_header)], StatusCode::FORBIDDEN).await;
    expect_ws_http_status(
        addr1,
        &[
            ("Cookie", &cookie_header),
            ("Origin", "http://evil.example"),
        ],
        StatusCode::FORBIDDEN,
    )
    .await;

    // 2e. Wrong X-Remote-Password + valid Cookie MUST return 401 and NEVER fall back to Cookie!
    expect_ws_http_status(
        addr1,
        &[
            ("Origin", &valid_origin),
            ("Cookie", &cookie_header),
            (REMOTE_PASSWORD_HEADER, "wrong-password-123456"),
        ],
        StatusCode::UNAUTHORIZED,
    )
    .await;

    // 2f. Valid Cookie + valid Origin WS upgrade works end-to-end with binary WireFrame protocol!
    let ws_req = build_ws_request(
        addr1,
        &[("Origin", &valid_origin), ("Cookie", &cookie_header)],
    );
    let (mut ws_stream, ws_resp) = connect_async(ws_req).await.expect("cookie WS connect");
    assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    // Attempt to claim RemoteDesktop over cookie-auth WS -> server clamps to Web.
    let hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind: ClientKind::RemoteDesktop,
        vt_build_id: Some("web-xterm".to_string()),
        supports_snapshot: false,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    })
    .unwrap();
    ws_stream
        .send(Message::Binary(try_encode_frame(&hello).unwrap()))
        .await
        .expect("send Hello");

    let first = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("welcome timeout")
        .expect("welcome stream item")
        .expect("welcome ws msg");
    let Message::Binary(welcome_bytes) = first else {
        panic!("expected Binary Welcome frame, got {first:?}");
    };
    let welcome = decode_frame(&welcome_bytes)
        .unwrap()
        .parse_server_control()
        .unwrap()
        .unwrap();
    assert!(matches!(welcome, ServerControl::Welcome { is_local: false, .. }));

    // Next frame should be StateSnapshot.
    let second = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("snapshot timeout")
        .expect("snapshot item")
        .expect("snapshot ws msg");
    let Message::Binary(snap_bytes) = second else {
        panic!("expected Binary StateSnapshot, got {second:?}");
    };
    assert!(matches!(
        decode_frame(&snap_bytes)
            .unwrap()
            .parse_server_control()
            .unwrap()
            .unwrap(),
        ServerControl::StateSnapshot { .. }
    ));

    // Ping / Pong roundtrip
    let ping = WireFrame::client_control(&ClientControl::Ping { nonce: 777 }).unwrap();
    ws_stream
        .send(Message::Binary(try_encode_frame(&ping).unwrap()))
        .await
        .expect("send Ping");
    let pong_msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("pong timeout")
        .expect("pong item")
        .expect("pong ws msg");
    let Message::Binary(pong_bytes) = pong_msg else {
        panic!("expected Binary Pong, got {pong_msg:?}");
    };
    assert_eq!(
        decode_frame(&pong_bytes)
            .unwrap()
            .parse_server_control()
            .unwrap()
            .unwrap(),
        ServerControl::Pong { nonce: 777 }
    );

    // Create a workspace/tab via WS and verify cookie-auth client is clamped to Web
    // (sending ResizeTab with DesktopFocus must be rejected with forbidden_resize_reason).
    let create_ws = WireFrame::client_control(&ClientControl::CreateWorkspace {
        name: None,
        color: String::new(),
        icon: String::new(),
        cwd: None,
        cols: Some(80),
        rows: Some(25),
        cell_w_px: Some(8),
        cell_h_px: Some(16),
        custom_title: None,
        initial_command: None,
    })
    .unwrap();
    ws_stream
        .send(Message::Binary(try_encode_frame(&create_ws).unwrap()))
        .await
        .expect("send CreateWorkspace");
    let created_snap_msg = tokio::time::timeout(Duration::from_secs(5), ws_stream.next())
        .await
        .expect("create workspace snapshot timeout")
        .expect("create workspace item")
        .expect("create workspace msg");
    let Message::Binary(created_snap_bytes) = created_snap_msg else {
        panic!("expected Binary StateSnapshot after CreateWorkspace");
    };
    let created_tab_id = match decode_frame(&created_snap_bytes)
        .unwrap()
        .parse_server_control()
        .unwrap()
        .unwrap()
    {
        ServerControl::StateSnapshot { tabs, .. } => tabs[0].id.clone(),
        other => panic!("expected StateSnapshot, got {other:?}"),
    };
    let spoof_resize = WireFrame::client_control(&ClientControl::ResizeTab {
        tab_id: created_tab_id,
        cols: 100,
        rows: 30,
        cell_w_px: 8,
        cell_h_px: 16,
        reason: ResizeReason::DesktopFocus,
    })
    .unwrap();
    ws_stream
        .send(Message::Binary(try_encode_frame(&spoof_resize).unwrap()))
        .await
        .expect("send spoofed DesktopFocus resize");
    let err_msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("error frame timeout")
        .expect("error frame item")
        .expect("error frame msg");
    let Message::Binary(err_bytes) = err_msg else {
        panic!("expected Binary Error frame");
    };
    assert!(matches!(
        decode_frame(&err_bytes)
            .unwrap()
            .parse_server_control()
            .unwrap()
            .unwrap(),
        ServerControl::Error { code, .. } if code == "forbidden_resize_reason"
    ));

    // 2g. POST /_remote/logout IMMEDIATELY closes the open WebSocket without waiting for client traffic!
    let (st_logout, hdrs_logout, _) = send_http(
        addr1,
        Method::POST,
        "/_remote/logout",
        &[("Origin", &valid_origin), ("Cookie", &cookie_header)],
        "",
    )
    .await;
    assert_eq!(st_logout, StatusCode::OK);
    let clear_cookie = hdrs_logout
        .get(header::SET_COOKIE)
        .expect("clearing Set-Cookie")
        .to_str()
        .unwrap();
    assert!(clear_cookie.contains("Max-Age=0"));

    let closed_event = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("open WS must close immediately upon /_remote/logout");
    match closed_event {
        Some(Ok(Message::Close(Some(frame)))) => {
            assert_eq!(frame.code, CloseCode::Policy);
        }
        Some(Ok(Message::Close(None))) | None => {}
        other => panic!("expected WS close after logout, got {other:?}"),
    }

    // Old session cookie is now revoked on both /_remote/status and /ws.
    let (_, _, post_logout_body) = send_http(
        addr1,
        Method::GET,
        "/_remote/status",
        &[("Cookie", &cookie_header)],
        "",
    )
    .await;
    let post_logout_json: serde_json::Value = serde_json::from_slice(&post_logout_body).unwrap();
    assert_eq!(post_logout_json["authenticated"], false);

    expect_ws_http_status(
        addr1,
        &[("Origin", &valid_origin), ("Cookie", &cookie_header)],
        StatusCode::UNAUTHORIZED,
    )
    .await;

    handle1.shutdown();
    mgr1.shutdown();

    // 3. Dedicated fresh server for X-Remote-Password brute-force -> 429 + Retry-After!
    // Also send rotating forged CF-Connecting-IP / X-Forwarded-For headers under trusted_proxy=none
    // to prove spoofed proxy headers cannot bypass per-IP rate limiting.
    let (_dir2, mgr2, handle2) = start_test_server("ratelimit", remote_cfg(VALID_PASSWORD)).await;
    let addr2 = handle2.bound_addr();

    for attempt in 1..=5 {
        let fake_ip = format!("198.51.100.{attempt}");
        expect_ws_http_status(
            addr2,
            &[
                (REMOTE_PASSWORD_HEADER, "bad-password-attempt"),
                ("CF-Connecting-IP", &fake_ip),
                ("X-Forwarded-For", &fake_ip),
            ],
            StatusCode::UNAUTHORIZED,
        )
        .await;
    }
    let retry_after = expect_ws_http_status(
        addr2,
        &[
            (REMOTE_PASSWORD_HEADER, VALID_PASSWORD),
            ("CF-Connecting-IP", "198.51.100.99"),
            ("X-Forwarded-For", "198.51.100.99"),
        ],
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    let retry_secs: u64 = retry_after
        .expect("Retry-After header on 429")
        .parse()
        .expect("numeric Retry-After");
    assert!((1..=60).contains(&retry_secs));

    // Login path shares the per-IP rate-limit bucket and also returns 429 with Retry-After!
    let origin2 = format!("http://{addr2}");
    let (st_login_429, hdrs_login_429, body_login_429) = send_http(
        addr2,
        Method::POST,
        "/_remote/login",
        &[("Content-Type", "application/json"), ("Origin", &origin2)],
        serde_json::json!({ "password": VALID_PASSWORD }).to_string(),
    )
    .await;
    assert_eq!(st_login_429, StatusCode::TOO_MANY_REQUESTS);
    assert!(hdrs_login_429.contains_key(header::RETRY_AFTER));
    let rl_json: serde_json::Value = serde_json::from_slice(&body_login_429).unwrap();
    assert!(rl_json["retry_after_secs"].as_u64().is_some_and(|s| s >= 1));

    handle2.shutdown();
    mgr2.shutdown();

    // 4. Local loopback HTTP listener always ignores proxy headers (X-Forwarded-Proto/Host/For).
    let (_dir3, mgr3, handle3) = start_test_server("no-proxy", remote_cfg(VALID_PASSWORD)).await;
    let addr3 = handle3.bound_addr();

    let (st_forged_origin, _, _) = send_http(
        addr3,
        Method::POST,
        "/_remote/login",
        &[
            ("Content-Type", "application/json"),
            ("Origin", "https://term.example.com"),
            ("X-Forwarded-Proto", "https"),
            ("X-Forwarded-Host", "term.example.com"),
            ("X-Forwarded-For", "203.0.113.42"),
        ],
        serde_json::json!({ "password": VALID_PASSWORD }).to_string(),
    )
    .await;
    assert_eq!(
        st_forged_origin,
        StatusCode::FORBIDDEN,
        "local 127.0.0.1 listener must reject forged X-Forwarded-Host/Proto proxy headers"
    );

    handle3.shutdown();
    mgr3.shutdown();
}

#[tokio::test]
async fn test_ws_lazy_snapshot_history_and_config_password_rotation_kick() {
    use dorat_core::protocol::SnapshotPhase;

    let dir = TempDirGuard::new("snapshot-reload");
    let initial_pw = "initial-password-123456";
    let rotated_pw = "rotated-password-654321";

    // Write initial config.toml with remote enabled (we bind ephemeral port 0 via rebind_remote_http).
    std::fs::write(
        dir.path.join("config.toml"),
        format!(
            "[remote]\nenabled = true\npassword = \"{initial_pw}\"\nbind_addr = \"127.0.0.1\"\nport = 31577\n"
        ),
    )
    .expect("write initial config.toml");

    let mut opts = dir.opts();
    opts.enable_remote_http = false;
    let mgr = ServerManager::new(opts).expect("ServerManager::new");

    // Rebind using ephemeral port 0 through ServerManager::rebind_remote_http.
    let mut cfg = mgr.config().remote;
    cfg.port = 0;
    mgr.rebind_remote_http(&cfg).await;
    let listen_addr_str = mgr
        .status_snapshot()
        .remote_listen_addr
        .expect("remote_listen_addr populated after rebind_remote_http");
    let addr: SocketAddr = listen_addr_str.parse().expect("parse bound SocketAddr");

    // Connect native RemoteDesktop WS client (supports_snapshot: true).
    let ws_req = build_ws_request(addr, &[(REMOTE_PASSWORD_HEADER, initial_pw)]);
    let (mut ws_stream, _) = connect_async(ws_req).await.expect("connect WS");

    let hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind: ClientKind::RemoteDesktop,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    })
    .unwrap();
    ws_stream
        .send(Message::Binary(try_encode_frame(&hello).unwrap()))
        .await
        .unwrap();

    // Drain Welcome + initial StateSnapshot.
    let _ = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .unwrap();

    // Create workspace + tab and inject scrollback rows so FramedSnapshot emits Ready + HistoryRecord + Finish.
    let create_ws = WireFrame::client_control(&ClientControl::CreateWorkspace {
        name: None,
        color: String::new(),
        icon: String::new(),
        cwd: None,
        cols: Some(80),
        rows: Some(25),
        cell_w_px: Some(8),
        cell_h_px: Some(16),
        custom_title: None,
        initial_command: None,
    })
    .unwrap();
    ws_stream
        .send(Message::Binary(try_encode_frame(&create_ws).unwrap()))
        .await
        .unwrap();

    let tab_id = loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws_stream.next())
            .await
            .expect("create workspace snapshot")
            .unwrap()
            .unwrap();
        if let Message::Binary(bytes) = msg
            && let Ok(WireFrame::ControlJson(_)) = decode_frame(&bytes)
            && let Ok(Some(ServerControl::StateSnapshot { tabs, .. })) =
                decode_frame(&bytes).unwrap().parse_server_control()
            && !tabs.is_empty()
        {
            break tabs[0].id.clone();
        }
    };

    // Push 120 lines into authoritative VT so scrollback history pages exist.
    let mut bulk = Vec::new();
    for i in 0..120 {
        bulk.extend_from_slice(format!("scrollback-line-{i:04}-payload-0123456789\r\n").as_bytes());
    }
    assert!(mgr.inject_tab_output(&tab_id, bulk));

    // Attach with prefer_snapshot = true and verify Ready -> HistoryRecord(s) -> Finish stream over WS!
    let attach = WireFrame::client_control(&ClientControl::AttachTab {
        tab_id: tab_id.clone(),
        last_seq: None,
        prefer_snapshot: true,
        cols: None,
        rows: None,
        cell_w_px: None,
        cell_h_px: None,
        reason: None,
    })
    .unwrap();
    ws_stream
        .send(Message::Binary(try_encode_frame(&attach).unwrap()))
        .await
        .unwrap();

    let mut saw_ready = false;
    let mut saw_history = false;
    let mut saw_finish = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_finish && tokio::time::Instant::now() < deadline {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .expect("snapshot chunk timeout")
            .unwrap()
            .unwrap();
        if let Message::Binary(bytes) = msg
            && let Ok(WireFrame::SnapshotChunk {
                tab_id: tid,
                phase,
                data,
                ..
            }) = decode_frame(&bytes)
            && tid == tab_id
        {
            match phase {
                SnapshotPhase::Ready => {
                    assert!(!data.is_empty());
                    saw_ready = true;
                }
                SnapshotPhase::HistoryRecord => {
                    assert!(saw_ready, "Ready must precede HistoryRecord");
                    assert!(!data.is_empty());
                    saw_history = true;
                }
                SnapshotPhase::Finish => {
                    assert!(saw_ready, "Ready must precede Finish");
                    saw_finish = true;
                }
            }
        }
    }
    assert!(saw_ready && saw_history && saw_finish);

    // Rotate password in config.toml and trigger hot-reload -> existing WS must disconnect immediately!
    std::fs::write(
        dir.path.join("config.toml"),
        format!(
            "[remote]\nenabled = true\npassword = \"{rotated_pw}\"\nbind_addr = \"127.0.0.1\"\nport = 31577\n"
        ),
    )
    .expect("write rotated config.toml");
    mgr.reload_config().await;

    let kicked = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(item) = ws_stream.next().await {
            match item {
                Ok(Message::Close(_)) => return true,
                Ok(_) => continue,
                Err(_) => return true,
            }
        }
        true
    })
    .await
    .expect("existing WS must close promptly on password rotation");
    assert!(kicked);

    // Old password rejected, new password accepted on the same bound listener.
    expect_ws_http_status(
        addr,
        &[(REMOTE_PASSWORD_HEADER, initial_pw)],
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let rotated_ws_req = build_ws_request(addr, &[(REMOTE_PASSWORD_HEADER, rotated_pw)]);
    let (_ws2, resp2) = connect_async(rotated_ws_req)
        .await
        .expect("rotated password WS connect");
    assert_eq!(resp2.status(), StatusCode::SWITCHING_PROTOCOLS);

    mgr.shutdown_async().await;
}

#[tokio::test]
async fn test_remote_desktop_password_ws_connect_and_kick() {
    let (_dir, mgr, handle) = start_test_server("desktop-ws", remote_cfg(VALID_PASSWORD)).await;
    let addr = handle.bound_addr();

    // Native remote desktop client authenticates via X-Remote-Password without Origin or Cookie.
    let ws_req = build_ws_request(addr, &[(REMOTE_PASSWORD_HEADER, VALID_PASSWORD)]);
    let (mut ws_stream, resp) = connect_async(ws_req)
        .await
        .expect("X-Remote-Password WS connect");
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    let hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind: ClientKind::RemoteDesktop,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    })
    .unwrap();
    ws_stream
        .send(Message::Binary(try_encode_frame(&hello).unwrap()))
        .await
        .expect("send Hello");

    let welcome_msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("welcome timeout")
        .expect("welcome item")
        .expect("welcome msg");
    let Message::Binary(bytes) = welcome_msg else {
        panic!("expected Binary Welcome");
    };
    assert!(matches!(
        decode_frame(&bytes)
            .unwrap()
            .parse_server_control()
            .unwrap()
            .unwrap(),
        ServerControl::Welcome { is_local: false, .. }
    ));

    // Drain StateSnapshot
    let _ = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("state snapshot");

    assert_eq!(mgr.status_snapshot().remote_clients, 1);

    // Kicking all remote clients (e.g. password rotation) immediately closes this WS too.
    assert_eq!(mgr.kick_remote_clients(None), 1);
    let close_ev = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("WS must close after kick_remote_clients");
    assert!(matches!(close_ev, Some(Ok(Message::Close(_))) | None));

    handle.shutdown();
    mgr.shutdown();
}

#[tokio::test]
async fn test_static_web_assets_gzip_and_dorat_web_dir_traversal_guard() {
    // Hold env lock for static-asset tests so embedded & DORAT_WEB_DIR checks never race.
    let _lock = WEB_ENV_LOCK.lock().await;

    // 1. Verify embedded pre-gzipped & raw assets over live HTTP when DORAT_WEB_DIR is unset.
    {
        let _clear = WebDirEnvGuard::clear();
        let (_dir, mgr, handle) = start_test_server("static-gz", remote_cfg(VALID_PASSWORD)).await;
        let addr = handle.bound_addr();

        // GET / with Accept-Encoding: gzip
        let (st_gz, hdrs_gz, body_gz) = send_http(
            addr,
            Method::GET,
            "/",
            &[("Accept-Encoding", "gzip, deflate")],
            "",
        )
        .await;
        assert_eq!(st_gz, StatusCode::OK);
        assert_eq!(
            hdrs_gz
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            hdrs_gz
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert_eq!(
            hdrs_gz.get(header::VARY).and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );
        assert_eq!(
            hdrs_gz
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert!(body_gz.starts_with(&[0x1f, 0x8b, 0x08]), "must be valid gzip");

        // GET / without Accept-Encoding -> raw uncompressed bytes
        let (st_raw, hdrs_raw, body_raw) = send_http(addr, Method::GET, "/", &[], "").await;
        assert_eq!(st_raw, StatusCode::OK);
        assert!(!hdrs_raw.contains_key(header::CONTENT_ENCODING));
        assert_eq!(
            hdrs_raw
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert!(body_gz.len() < body_raw.len(), "gzip should compress HTML");

        // Accept-Encoding: gzip;q=0 must also serve raw uncompressed bytes.
        let (st_q0, hdrs_q0, body_q0) = send_http(
            addr,
            Method::GET,
            "/",
            &[("Accept-Encoding", "gzip;q=0")],
            "",
        )
        .await;
        assert_eq!(st_q0, StatusCode::OK);
        assert!(!hdrs_q0.contains_key(header::CONTENT_ENCODING));
        assert_eq!(body_q0, body_raw);

        // HEAD / returns headers with empty body, and POST /index.html returns 405.
        let (st_head, hdrs_head, body_head) = send_http(
            addr,
            Method::HEAD,
            "/",
            &[("Accept-Encoding", "gzip")],
            "",
        )
        .await;
        assert_eq!(st_head, StatusCode::OK);
        assert!(body_head.is_empty());
        assert_eq!(
            hdrs_head
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );

        let (st_post_static, _, _) = send_http(addr, Method::POST, "/index.html", &[], "").await;
        assert_eq!(st_post_static, StatusCode::METHOD_NOT_ALLOWED);

        // Verify gzip payload decompresses byte-for-byte identically to raw HTML.
        let mut child = Command::new("gzip")
            .arg("-dc")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn system gzip -dc");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&body_gz)
            .expect("write gz bytes");
        let output = child.wait_with_output().expect("wait gzip -dc");
        assert!(output.status.success(), "gzip -dc must succeed");
        assert_eq!(output.stdout.as_slice(), body_raw.as_ref());
        let html_str = std::str::from_utf8(&body_raw).expect("UTF-8 index.html");
        assert!(html_str.contains("<!DOCTYPE html>"));
        assert!(html_str.contains("./js/app.js"));

        // Verify JS / CSS / vendor ES modules & exclusion of web/test/
        let (st_css, hdrs_css, _) = send_http(addr, Method::GET, "/style.css", &[], "").await;
        assert_eq!(st_css, StatusCode::OK);
        assert_eq!(
            hdrs_css
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/css; charset=utf-8")
        );

        let (st_js, hdrs_js, _) = send_http(
            addr,
            Method::GET,
            "/vendor/xterm.mjs",
            &[("Accept-Encoding", "gzip")],
            "",
        )
        .await;
        assert_eq!(st_js, StatusCode::OK);
        assert_eq!(
            hdrs_js
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/javascript; charset=utf-8")
        );
        assert_eq!(
            hdrs_js
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );

        let (st_test_excluded, _, _) =
            send_http(addr, Method::GET, "/test/scale.test.mjs", &[], "").await;
        assert_eq!(st_test_excluded, StatusCode::NOT_FOUND);
        assert!(serve_embedded_asset("/test/scale.test.mjs", false).is_none());

        handle.shutdown();
        mgr.shutdown();
    }

    // 2. Verify DORAT_WEB_DIR hot-reload and strict canonical path-traversal + symlink escape blocking.
    let tmp_root = TempDirGuard::new("webdir");
    let web_dir = tmp_root.path.join("web");
    let outside_secret = tmp_root.path.join("secret.txt");
    std::fs::create_dir_all(web_dir.join("js")).unwrap();
    std::fs::write(web_dir.join("index.html"), b"<html>hot-reload-ok</html>").unwrap();
    std::fs::write(web_dir.join("js/app.js"), b"console.log('hot');").unwrap();
    std::fs::write(&outside_secret, b"TOP_SECRET_DATA").unwrap();

    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(&outside_secret, web_dir.join("escape.txt"));
    }

    // Direct unit checks on serve_web_asset_from_dir
    let ok_index = serve_web_asset_from_dir(&web_dir, "/").expect("hot-reload index.html");
    assert_eq!(ok_index.body, b"<html>hot-reload-ok</html>");
    assert!(!ok_index.is_gzip);

    for bad_path in [
        "../../etc/passwd",
        "/../../etc/passwd",
        "/../secret.txt",
        "/js/../../secret.txt",
        "/%2e%2e/secret.txt",
        "/%2e%2e/%2e%2e/etc/passwd",
        "/..\\secret.txt",
        "/index.html\0.txt",
        "/index.html%00.txt",
        "/escape.txt", // symlink escaping web_dir!
    ] {
        assert!(
            serve_web_asset_from_dir(&web_dir, bad_path).is_none(),
            "DORAT_WEB_DIR must reject traversal/escape path: {bad_path:?}"
        );
    }

    // Live HTTP checks with DORAT_WEB_DIR set, including raw TCP un-normalized `..` paths.
    {
        let _set = WebDirEnvGuard::set(&web_dir);
        let (_dir, mgr, handle) =
            start_test_server("hot-reload-http", remote_cfg(VALID_PASSWORD)).await;
        let addr = handle.bound_addr();

        let (st_hot, hdrs_hot, body_hot) = send_http(
            addr,
            Method::GET,
            "/",
            &[("Accept-Encoding", "gzip")],
            "",
        )
        .await;
        assert_eq!(st_hot, StatusCode::OK);
        assert!(!hdrs_hot.contains_key(header::CONTENT_ENCODING));
        assert_eq!(body_hot.as_ref(), b"<html>hot-reload-ok</html>");

        let raw_traversal = send_raw_http_request(
            addr,
            &format!(
                "GET /../../etc/passwd HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            raw_traversal.starts_with("HTTP/1.1 404 "),
            "expected 404 for raw traversal, got: {raw_traversal}"
        );

        let raw_encoded_traversal = send_raw_http_request(
            addr,
            &format!(
                "GET /%2e%2e/secret.txt HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            raw_encoded_traversal.starts_with("HTTP/1.1 404 "),
            "expected 404 for percent-encoded traversal, got: {raw_encoded_traversal}"
        );

        let (st_symlink, _, _) = send_http(addr, Method::GET, "/escape.txt", &[], "").await;
        assert_eq!(st_symlink, StatusCode::NOT_FOUND);

        handle.shutdown();
        mgr.shutdown();
    }
}

#[tokio::test]
async fn test_select_server_close_frame_away_vs_policy() {
    let dir = TempDirGuard::new("close-frame-unit");
    let mut opts = dir.opts();
    opts.enable_remote_http = false;
    std::fs::write(
        &opts.config_path,
        format!("[remote]\nenabled = true\npassword = \"{VALID_PASSWORD}\"\n"),
    )
    .expect("write config.toml");
    let mgr = ServerManager::new(opts).expect("ServerManager::new");

    let valid_tok = mgr.auth_guard().issue_session().expect("issue session");
    let (_cid, outbound) = mgr.register_client(false, Some(valid_tok.clone()));

    // Listener rebind/shutdown with valid cookie session -> CloseCode::Away (1001).
    let rebind_cookie =
        select_server_close_frame(&outbound, &mgr, Some(&valid_tok), true);
    assert_eq!(rebind_cookie.code, CloseCode::Away);

    // Listener rebind/shutdown for password-auth RemoteDesktop (no cookie) -> CloseCode::Away (1001).
    let rebind_desktop = select_server_close_frame(&outbound, &mgr, None, true);
    assert_eq!(rebind_desktop.code, CloseCode::Away);

    // Revoked session -> CloseCode::Policy (1008), even if listener is also shutting down.
    mgr.auth_guard().revoke_session(&valid_tok);
    let revoked = select_server_close_frame(&outbound, &mgr, Some(&valid_tok), false);
    assert_eq!(revoked.code, CloseCode::Policy);
    let revoked_during_rebind =
        select_server_close_frame(&outbound, &mgr, Some(&valid_tok), true);
    assert_eq!(revoked_during_rebind.code, CloseCode::Policy);

    // Server shutdown -> CloseCode::Away (1001).
    mgr.shutdown();
    let shutting_down = select_server_close_frame(&outbound, &mgr, None, false);
    assert_eq!(shutting_down.code, CloseCode::Away);
}

#[tokio::test]
async fn test_http_listener_rebind_sends_close_code_away_and_logout_sends_policy() {
    let dir = TempDirGuard::new("http-rebind-close-code");
    std::fs::write(
        dir.path.join("config.toml"),
        format!(
            "[remote]\nenabled = true\npassword = \"{VALID_PASSWORD}\"\nbind_addr = \"127.0.0.1\"\nport = 0\n"
        ),
    )
    .expect("write config.toml");

    let mut opts = dir.opts();
    opts.enable_remote_http = false;
    let mgr = ServerManager::new(opts).expect("ServerManager::new");

    let mut cfg = mgr.config().remote;
    cfg.port = 0;
    mgr.rebind_remote_http(&cfg).await;
    let addr1: SocketAddr = mgr
        .status_snapshot()
        .remote_listen_addr
        .expect("bound addr 1")
        .parse()
        .expect("parse addr 1");

    // 1. Log in and establish cookie-authenticated WebSocket on listener #1.
    let origin1 = format!("http://{addr1}");
    let (status, headers, _) = send_http(
        addr1,
        Method::POST,
        "/_remote/login",
        &[("origin", &origin1), ("content-type", "application/json")],
        format!(r#"{{"password":"{VALID_PASSWORD}"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cookie_pair = extract_cookie_pair_from_set_cookie(&headers);

    let ws_req1 = build_ws_request(addr1, &[("Origin", &origin1), ("Cookie", &cookie_pair)]);
    let (mut ws1, _) = connect_async(ws_req1).await.expect("connect WS #1");
    let hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind: ClientKind::Web,
        vt_build_id: Some("web-xterm".to_string()),
        supports_snapshot: false,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    })
    .unwrap();
    ws1.send(Message::Binary(try_encode_frame(&hello).unwrap()))
        .await
        .expect("send Hello #1");

    let welcome_msg = tokio::time::timeout(Duration::from_secs(2), ws1.next())
        .await
        .expect("welcome timeout")
        .expect("welcome item")
        .expect("welcome msg");
    let Message::Binary(welcome_bytes) = welcome_msg else {
        panic!("expected Binary Welcome, got {welcome_msg:?}");
    };
    match decode_frame(&welcome_bytes)
        .unwrap()
        .parse_server_control()
        .unwrap()
        .unwrap()
    {
        ServerControl::Welcome {
            server_instance_id, ..
        } => {
            assert_eq!(server_instance_id, mgr.server_instance_id());
        }
        other => panic!("expected Welcome, got {other:?}"),
    }
    // Drain initial StateSnapshot.
    let _ = tokio::time::timeout(Duration::from_secs(2), ws1.next())
        .await
        .expect("snapshot timeout");

    // 2. Rebind HTTP listener (same password, new port) -> WS #1 MUST receive CloseCode::Away (1001)!
    mgr.rebind_remote_http(&cfg).await;
    let rebind_close_code = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(item) = ws1.next().await {
            if let Ok(Message::Close(Some(cf))) = item {
                return Some(cf.code);
            }
        }
        None
    })
    .await
    .expect("WS #1 must close promptly on listener rebind");
    assert_eq!(
        rebind_close_code,
        Some(CloseCode::Away),
        "HTTP listener rebind must send CloseCode::Away (1001), never 1008"
    );

    // 3. Session cookie remains valid on listener #2; explicit logout revokes with CloseCode::Policy (1008).
    let addr2: SocketAddr = mgr
        .status_snapshot()
        .remote_listen_addr
        .expect("bound addr 2")
        .parse()
        .expect("parse addr 2");
    let origin2 = format!("http://{addr2}");
    let (st_status, _, st_body) = send_http(
        addr2,
        Method::GET,
        "/_remote/status",
        &[("cookie", &cookie_pair)],
        "",
    )
    .await;
    assert_eq!(st_status, StatusCode::OK);
    let st_json: serde_json::Value = serde_json::from_slice(&st_body).expect("status JSON");
    assert_eq!(st_json["authenticated"], true);
    assert!(st_json["theme"].is_object());

    let ws_req2 = build_ws_request(addr2, &[("Origin", &origin2), ("Cookie", &cookie_pair)]);
    let (mut ws2, _) = connect_async(ws_req2).await.expect("connect WS #2");
    ws2.send(Message::Binary(try_encode_frame(&hello).unwrap()))
        .await
        .expect("send Hello #2");
    let _ = tokio::time::timeout(Duration::from_secs(2), ws2.next())
        .await
        .expect("welcome #2");
    let _ = tokio::time::timeout(Duration::from_secs(2), ws2.next())
        .await
        .expect("snapshot #2");

    let (logout_st, _, _) = send_http(
        addr2,
        Method::POST,
        "/_remote/logout",
        &[("origin", &origin2), ("cookie", &cookie_pair)],
        "",
    )
    .await;
    assert_eq!(logout_st, StatusCode::OK);

    let logout_close_code = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(item) = ws2.next().await {
            if let Ok(Message::Close(Some(cf))) = item {
                return Some(cf.code);
            }
        }
        None
    })
    .await
    .expect("WS #2 must close promptly on session logout");
    assert_eq!(
        logout_close_code,
        Some(CloseCode::Policy),
        "session revocation/logout must send CloseCode::Policy (1008)"
    );

    mgr.shutdown_async().await;
}

fn build_tunnel_http_req(
    public_hostname: &str,
    method: Method,
    uri: &str,
    extra_headers: &[(&str, &str)],
    body: impl Into<Bytes>,
) -> TunnelHttpRequest {
    let mut headers = HeaderMap::new();
    for (k, v) in extra_headers {
        let name = http::header::HeaderName::from_bytes(k.as_bytes()).expect("valid header name");
        let val = http::header::HeaderValue::from_str(v).expect("valid header value");
        headers.append(name, val);
    }
    TunnelHttpRequest {
        public_hostname: public_hostname.to_string(),
        method,
        uri: uri.parse().expect("valid URI"),
        headers,
        body: body.into(),
    }
}

fn build_tunnel_ws_req(
    public_hostname: &str,
    uri: &str,
    extra_headers: &[(&str, &str)],
) -> TunnelWsRequest {
    let mut headers = HeaderMap::new();
    for (k, v) in extra_headers {
        let name = http::header::HeaderName::from_bytes(k.as_bytes()).expect("valid header name");
        let val = http::header::HeaderValue::from_str(v).expect("valid header value");
        headers.append(name, val);
    }
    TunnelWsRequest {
        public_hostname: public_hostname.to_string(),
        method: Method::GET,
        uri: uri.parse().expect("valid URI"),
        headers,
    }
}

#[tokio::test]
async fn test_tunnel_http_origin_and_secure_cookie() {
    let dir = TempDirGuard::new("tunnel-http-origin");
    let mgr = ServerManager::new(dir.opts()).expect("ServerManager::new");
    mgr.auth_guard().update_password(VALID_PASSWORD);

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let origin = ServerTunnelOrigin::new(
        Arc::clone(&mgr),
        shutdown_rx,
        Arc::new(AtomicBool::new(false)),
    );

    // 1. Valid HTTPS Origin matching public_hostname -> 200 OK + Secure cookie (even with trusted_proxy == "none").
    let login_ok = origin
        .handle_http(build_tunnel_http_req(
            "foo.trycloudflare.com",
            Method::POST,
            "/_remote/login",
            &[
                ("origin", "https://foo.trycloudflare.com"),
                ("cf-connecting-ip", "203.0.113.10"),
                ("content-type", "application/json"),
            ],
            format!(r#"{{"password":"{VALID_PASSWORD}"}}"#),
        ))
        .await;
    assert_eq!(login_ok.status, StatusCode::OK);
    let set_cookie = login_ok
        .headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie header on tunnel login")
        .to_str()
        .expect("ASCII Set-Cookie");
    assert!(
        set_cookie.contains(SESSION_COOKIE_NAME)
            && set_cookie.contains("HttpOnly")
            && set_cookie.contains("SameSite=Lax")
            && set_cookie.contains("Secure"),
        "CloudflareTunnel login must issue HttpOnly; SameSite=Lax; Secure cookie, got: {set_cookie}"
    );
    let cookie_pair = extract_cookie_pair_from_set_cookie(&login_ok.headers);

    // Case-insensitive host + explicit :443 port also accepted.
    let login_case_ok = origin
        .handle_http(build_tunnel_http_req(
            "foo.trycloudflare.com",
            Method::POST,
            "/_remote/login",
            &[
                ("origin", "https://FOO.TryCloudflare.COM:443"),
                ("cf-connecting-ip", "203.0.113.10"),
                ("content-type", "application/json"),
            ],
            format!(r#"{{"password":"{VALID_PASSWORD}"}}"#),
        ))
        .await;
    assert_eq!(login_case_ok.status, StatusCode::OK);

    // Status endpoint recognizes the issued session cookie.
    let status_resp = origin
        .handle_http(build_tunnel_http_req(
            "foo.trycloudflare.com",
            Method::GET,
            "/_remote/status",
            &[("cookie", &cookie_pair)],
            "",
        ))
        .await;
    assert_eq!(status_resp.status, StatusCode::OK);
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_resp.body).expect("status JSON");
    assert_eq!(status_json["authenticated"], true);
    assert!(status_json["theme"].is_object());

    // 2. Wrong scheme, wrong host, non-443 port, null, or missing Origin -> 403 Forbidden.
    for bad_origin in [
        Some("https://evil.example"),
        Some("http://foo.trycloudflare.com"),
        Some("https://foo.trycloudflare.com:8443"),
        Some("null"),
        None,
    ] {
        let mut hdrs = vec![
            ("cf-connecting-ip", "203.0.113.10"),
            ("content-type", "application/json"),
        ];
        if let Some(o) = bad_origin {
            hdrs.push(("origin", o));
        }
        let resp = origin
            .handle_http(build_tunnel_http_req(
                "foo.trycloudflare.com",
                Method::POST,
                "/_remote/login",
                &hdrs,
                format!(r#"{{"password":"{VALID_PASSWORD}"}}"#),
            ))
            .await;
        assert_eq!(
            resp.status,
            StatusCode::FORBIDDEN,
            "expected 403 Forbidden for bad Origin {bad_origin:?}"
        );
    }

    // 3. Per-IP rate limit uses CF-Connecting-IP: 5 failed logins -> 401, 6th -> 429 Too Many Requests.
    for attempt in 0..5 {
        let fail_resp = origin
            .handle_http(build_tunnel_http_req(
                "foo.trycloudflare.com",
                Method::POST,
                "/_remote/login",
                &[
                    ("origin", "https://foo.trycloudflare.com"),
                    ("cf-connecting-ip", "198.51.100.77"),
                    ("content-type", "application/json"),
                ],
                r#"{"password":"wrong-password-1234"}"#,
            ))
            .await;
        assert_eq!(
            fail_resp.status,
            StatusCode::UNAUTHORIZED,
            "attempt #{attempt} should return 401"
        );
    }
    let limited = origin
        .handle_http(build_tunnel_http_req(
            "foo.trycloudflare.com",
            Method::POST,
            "/_remote/login",
            &[
                ("origin", "https://foo.trycloudflare.com"),
                ("cf-connecting-ip", "198.51.100.77"),
                ("content-type", "application/json"),
            ],
            format!(r#"{{"password":"{VALID_PASSWORD}"}}"#),
        ))
        .await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.headers.contains_key(header::RETRY_AFTER));

    // A different CF-Connecting-IP is isolated and still allowed.
    let other_ip = origin
        .handle_http(build_tunnel_http_req(
            "foo.trycloudflare.com",
            Method::POST,
            "/_remote/login",
            &[
                ("origin", "https://foo.trycloudflare.com"),
                ("cf-connecting-ip", "198.51.100.78"),
                ("content-type", "application/json"),
            ],
            format!(r#"{{"password":"{VALID_PASSWORD}"}}"#),
        ))
        .await;
    assert_eq!(other_ip.status, StatusCode::OK);

    mgr.shutdown_async().await;
}

#[tokio::test]
async fn test_tunnel_websocket_upgrade_without_hop_by_hop_headers() {
    let dir = TempDirGuard::new("tunnel-ws-upgrade");
    let mgr = ServerManager::new(dir.opts()).expect("ServerManager::new");
    mgr.auth_guard().update_password(VALID_PASSWORD);

    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let origin = ServerTunnelOrigin::new(
        Arc::clone(&mgr),
        shutdown_rx,
        Arc::new(AtomicBool::new(false)),
    );

    // Issue a session cookie over the tunnel first.
    let login = origin
        .handle_http(build_tunnel_http_req(
            "foo.trycloudflare.com",
            Method::POST,
            "/_remote/login",
            &[
                ("origin", "https://foo.trycloudflare.com"),
                ("cf-connecting-ip", "203.0.113.20"),
                ("content-type", "application/json"),
            ],
            format!(r#"{{"password":"{VALID_PASSWORD}"}}"#),
        ))
        .await;
    assert_eq!(login.status, StatusCode::OK);
    let cookie_pair = extract_cookie_pair_from_set_cookie(&login.headers);

    // RFC 6455 §1.3 test vector key and expected accept value.
    const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
    const EXPECTED_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

    // 1. Cookie auth with NO Connection / Upgrade headers (stripped by Cloudflare Edge) -> Accept 101.
    let decision = origin
        .handle_websocket(build_tunnel_ws_req(
            "foo.trycloudflare.com",
            "/ws",
            &[
                ("origin", "https://foo.trycloudflare.com"),
                ("cookie", &cookie_pair),
                ("sec-websocket-version", "13"),
                ("sec-websocket-key", WS_KEY),
            ],
        ))
        .await;
    match decision {
        TunnelWsDecision::Accept {
            response,
            on_upgraded,
        } => {
            assert_eq!(response.status, StatusCode::SWITCHING_PROTOCOLS);
            assert_eq!(
                response.headers.get(header::UPGRADE).and_then(|v| v.to_str().ok()),
                Some("websocket")
            );
            assert_eq!(
                response.headers.get(header::CONNECTION).and_then(|v| v.to_str().ok()),
                Some("Upgrade")
            );
            assert_eq!(
                response
                    .headers
                    .get(header::SEC_WEBSOCKET_ACCEPT)
                    .and_then(|v| v.to_str().ok()),
                Some(EXPECTED_ACCEPT)
            );
            assert_eq!(
                response
                    .headers
                    .get(header::X_CONTENT_TYPE_OPTIONS)
                    .and_then(|v| v.to_str().ok()),
                Some("nosniff")
            );
            drop(on_upgraded);
        }
        TunnelWsDecision::Reject(resp) => {
            panic!("expected Accept 101 for Cookie tunnel WS, got Reject {:?}", resp.status);
        }
    }

    // 2. X-Remote-Password + valid Origin (still NO Connection / Upgrade headers) -> Accept 101.
    let pw_decision = origin
        .handle_websocket(build_tunnel_ws_req(
            "foo.trycloudflare.com",
            "/ws",
            &[
                ("origin", "https://foo.trycloudflare.com"),
                (REMOTE_PASSWORD_HEADER, VALID_PASSWORD),
                ("sec-websocket-version", "13"),
                ("sec-websocket-key", WS_KEY),
            ],
        ))
        .await;
    match pw_decision {
        TunnelWsDecision::Accept {
            response,
            on_upgraded,
        } => {
            assert_eq!(response.status, StatusCode::SWITCHING_PROTOCOLS);
            assert_eq!(
                response
                    .headers
                    .get(header::SEC_WEBSOCKET_ACCEPT)
                    .and_then(|v| v.to_str().ok()),
                Some(EXPECTED_ACCEPT)
            );
            drop(on_upgraded);
        }
        TunnelWsDecision::Reject(resp) => {
            panic!(
                "expected Accept 101 for X-Remote-Password tunnel WS, got Reject {:?}",
                resp.status
            );
        }
    }

    // 3. STRICT TUNNEL ORIGIN RULE (Astra #9): missing or mismatched Origin with valid
    // X-Remote-Password MUST be rejected with 403 Forbidden BEFORE checking credentials!
    for bad_origin in [
        None,
        Some("https://evil.example"),
        Some("http://foo.trycloudflare.com"),
    ] {
        let mut hdrs = vec![
            (REMOTE_PASSWORD_HEADER, VALID_PASSWORD),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", WS_KEY),
        ];
        if let Some(o) = bad_origin {
            hdrs.push(("origin", o));
        }
        match origin
            .handle_websocket(build_tunnel_ws_req("foo.trycloudflare.com", "/ws", &hdrs))
            .await
        {
            TunnelWsDecision::Reject(resp) => {
                assert_eq!(
                    resp.status,
                    StatusCode::FORBIDDEN,
                    "X-Remote-Password over CloudflareTunnel with Origin={bad_origin:?} must return 403"
                );
            }
            TunnelWsDecision::Accept { .. } => {
                panic!("must reject X-Remote-Password over tunnel with Origin={bad_origin:?}");
            }
        }
    }

    // 4. Bad password with valid Origin -> 401 Unauthorized.
    match origin
        .handle_websocket(build_tunnel_ws_req(
            "foo.trycloudflare.com",
            "/ws",
            &[
                ("origin", "https://foo.trycloudflare.com"),
                ("cf-connecting-ip", "203.0.113.21"),
                (REMOTE_PASSWORD_HEADER, "wrong-password-1234"),
                ("sec-websocket-version", "13"),
                ("sec-websocket-key", WS_KEY),
            ],
        ))
        .await
    {
        TunnelWsDecision::Reject(resp) => assert_eq!(resp.status, StatusCode::UNAUTHORIZED),
        TunnelWsDecision::Accept { .. } => panic!("must reject invalid password"),
    }

    // 5. Missing Sec-WebSocket-Key -> 400 Bad Request.
    match origin
        .handle_websocket(build_tunnel_ws_req(
            "foo.trycloudflare.com",
            "/ws",
            &[
                ("origin", "https://foo.trycloudflare.com"),
                (REMOTE_PASSWORD_HEADER, VALID_PASSWORD),
                ("sec-websocket-version", "13"),
            ],
        ))
        .await
    {
        TunnelWsDecision::Reject(resp) => assert_eq!(resp.status, StatusCode::BAD_REQUEST),
        TunnelWsDecision::Accept { .. } => panic!("must reject missing Sec-WebSocket-Key"),
    }

    // 6. Wrong Sec-WebSocket-Version -> 400 Bad Request.
    match origin
        .handle_websocket(build_tunnel_ws_req(
            "foo.trycloudflare.com",
            "/ws",
            &[
                ("origin", "https://foo.trycloudflare.com"),
                (REMOTE_PASSWORD_HEADER, VALID_PASSWORD),
                ("sec-websocket-version", "12"),
                ("sec-websocket-key", WS_KEY),
            ],
        ))
        .await
    {
        TunnelWsDecision::Reject(resp) => assert_eq!(resp.status, StatusCode::BAD_REQUEST),
        TunnelWsDecision::Accept { .. } => panic!("must reject wrong Sec-WebSocket-Version"),
    }

    // 7. Unknown WebSocket path -> 404 Not Found.
    match origin
        .handle_websocket(build_tunnel_ws_req(
            "foo.trycloudflare.com",
            "/not-ws",
            &[
                ("origin", "https://foo.trycloudflare.com"),
                (REMOTE_PASSWORD_HEADER, VALID_PASSWORD),
                ("sec-websocket-version", "13"),
                ("sec-websocket-key", WS_KEY),
            ],
        ))
        .await
    {
        TunnelWsDecision::Reject(resp) => assert_eq!(resp.status, StatusCode::NOT_FOUND),
        TunnelWsDecision::Accept { .. } => panic!("must reject non-/ws path"),
    }

    mgr.shutdown_async().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ws_batches_and_compresses_pty_burst_and_paces_remote_history() {
    use dorat_core::protocol::SnapshotPhase;

    // Part A: Deterministic ClientOutbound remote HistoryRecord pacing gate
    // (4 chunks / 16 KiB per 20 ms window) with instant high_prio preemption.
    {
        let (sender, outbound) = create_client_outbound();
        let budget = SnapshotBudget::new(1024 * 1024);

        // 1. Chunk-count cap (REMOTE_HISTORY_MAX_CHUNKS = 4 chunks of 1 KiB each).
        let mut raw = vec![b'R'; 100];
        let mut history_ranges = Vec::new();
        for i in 0..6u8 {
            let start = raw.len();
            raw.resize(start + 1024, b'A' + i);
            history_ranges.push(start..raw.len());
        }
        let snap = Arc::new(dorat_vt::FramedSnapshot {
            raw: Arc::from(raw.into_boxed_slice()),
            ready_range: 0..100,
            history_ranges,
        });
        let lease = budget
            .try_acquire(snap.raw.len())
            .expect("acquire snapshot budget");
        let ready = WireFrame::SnapshotChunk {
            tab_id: "tab-pace".to_string(),
            sync_id: 1,
            snapshot_seq: 10,
            phase: SnapshotPhase::Ready,
            data: Bytes::from_static(b"ready-screen"),
        };
        let cursor = HistoryCursor::new("tab-pace".to_string(), 1, 10, snap, lease);
        assert!(sender.enqueue_snapshot_ready_and_history("tab-pace", ready, cursor));

        let mut pacer = RemoteHistoryPacer::new();
        assert!(matches!(
            outbound.try_next_frame_with_history_gate(true, &mut pacer),
            Some(WireFrame::SnapshotChunk {
                phase: SnapshotPhase::Ready,
                ..
            })
        ));
        for idx in 0..REMOTE_HISTORY_MAX_CHUNKS {
            assert!(
                matches!(
                    outbound.try_next_frame_with_history_gate(true, &mut pacer),
                    Some(WireFrame::SnapshotChunk {
                        phase: SnapshotPhase::HistoryRecord,
                        ..
                    })
                ),
                "expected HistoryRecord #{idx} within first pacing window"
            );
        }
        assert!(
            outbound
                .try_next_frame_with_history_gate(true, &mut pacer)
                .is_none(),
            "5th HistoryRecord chunk in same 20 ms window must be gated by RemoteHistoryPacer"
        );

        // High-priority live frame must immediately wake and preempt paced history.
        let sender_wake = sender.clone();
        let wake_task = tokio::spawn(async move {
            tokio::task::yield_now().await;
            assert!(sender_wake.enqueue_high_prio(
                WireFrame::PtyOutput {
                    tab_id: "tab-pace".to_string(),
                    seq: 11,
                    data: Bytes::from_static(b"live-echo"),
                },
                Some("tab-pace"),
            ));
        });
        let woken = tokio::time::timeout(
            Duration::from_secs(1),
            outbound.next_frame_with_history_gate(true, &mut pacer),
        )
        .await
        .expect("live frame must wake paced history gate")
        .expect("expected woken live frame");
        wake_task.await.expect("wake task join");
        assert!(
            matches!(woken, WireFrame::PtyOutput { seq: 11, .. }),
            "live PtyOutput must preempt paced HistoryRecord; got {woken:?}"
        );

        // Remaining 2 HistoryRecord chunks + Finish drain once the 20 ms window refreshes.
        let mut remaining_hist = 0usize;
        let mut saw_finish = false;
        while !saw_finish {
            let frame = tokio::time::timeout(
                Duration::from_secs(1),
                outbound.next_frame_with_history_gate(true, &mut pacer),
            )
            .await
            .expect("paced history drain timeout")
            .expect("expected history/finish frame");
            match frame {
                WireFrame::SnapshotChunk {
                    phase: SnapshotPhase::HistoryRecord,
                    ..
                } => remaining_hist += 1,
                WireFrame::SnapshotChunk {
                    phase: SnapshotPhase::Finish,
                    ..
                } => saw_finish = true,
                other => panic!("unexpected frame during history drain: {other:?}"),
            }
        }
        assert_eq!(remaining_hist, 2);

        // 2. Byte-budget cap (REMOTE_HISTORY_MAX_BYTES = 16 KiB -> 2 x 10 KiB chunks gate 3rd).
        let mut big_raw = vec![b'R'; 64];
        let mut big_ranges = Vec::new();
        for i in 0..3u8 {
            let start = big_raw.len();
            big_raw.resize(start + 10 * 1024, b'a' + i);
            big_ranges.push(start..big_raw.len());
        }
        let big_snap = Arc::new(dorat_vt::FramedSnapshot {
            raw: Arc::from(big_raw.into_boxed_slice()),
            ready_range: 0..64,
            history_ranges: big_ranges,
        });
        let big_lease = budget
            .try_acquire(big_snap.raw.len())
            .expect("acquire big snapshot budget");
        let big_ready = WireFrame::SnapshotChunk {
            tab_id: "tab-bytes".to_string(),
            sync_id: 2,
            snapshot_seq: 20,
            phase: SnapshotPhase::Ready,
            data: Bytes::from_static(b"ready-big"),
        };
        let big_cursor =
            HistoryCursor::new("tab-bytes".to_string(), 2, 20, big_snap, big_lease);
        assert!(sender.enqueue_snapshot_ready_and_history("tab-bytes", big_ready, big_cursor));

        let mut byte_pacer = RemoteHistoryPacer::new();
        assert!(matches!(
            outbound.try_next_frame_with_history_gate(true, &mut byte_pacer),
            Some(WireFrame::SnapshotChunk {
                phase: SnapshotPhase::Ready,
                ..
            })
        ));
        assert!(matches!(
            outbound.try_next_frame_with_history_gate(true, &mut byte_pacer),
            Some(WireFrame::SnapshotChunk {
                phase: SnapshotPhase::HistoryRecord,
                ..
            })
        ));
        assert!(matches!(
            outbound.try_next_frame_with_history_gate(true, &mut byte_pacer),
            Some(WireFrame::SnapshotChunk {
                phase: SnapshotPhase::HistoryRecord,
                ..
            })
        ));
        assert!(
            outbound
                .try_next_frame_with_history_gate(true, &mut byte_pacer)
                .is_none(),
            "3rd 10 KiB HistoryRecord chunk must be gated once 16 KiB byte budget is exhausted"
        );
    }

    // Part B: Real WebSocket compressed batch writer & inbound decode_wire_packet.
    let (_dir, mgr, handle) = start_test_server("ws-batch-compress", remote_cfg(VALID_PASSWORD)).await;
    let addr = handle.bound_addr();

    let ws_req = build_ws_request(addr, &[(REMOTE_PASSWORD_HEADER, VALID_PASSWORD)]);
    let (mut ws_stream, _) = connect_async(ws_req).await.expect("connect WS");

    let hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind: ClientKind::RemoteDesktop,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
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
    .unwrap();
    ws_stream
        .send(Message::Binary(encode_wire_packet(&[hello], true).unwrap()))
        .await
        .expect("send Hello");

    // Wait for Welcome (with auto_attached_tab_id) + SnapshotChunk(Ready).
    let mut attached_tab_id: Option<String> = None;
    let mut saw_ready = false;
    let init_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(attached_tab_id.is_some() && saw_ready) && tokio::time::Instant::now() < init_deadline {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .expect("init WS timeout")
            .expect("WS stream item")
            .expect("WS frame ok");
        if let Message::Binary(bytes) = msg {
            for frame in decode_wire_packet(&bytes).expect("decode_wire_packet init") {
                match frame {
                    WireFrame::SnapshotChunk {
                        tab_id,
                        phase: SnapshotPhase::Ready,
                        ..
                    } if attached_tab_id.as_deref() == Some(tab_id.as_str()) => {
                        saw_ready = true;
                    }
                    other => {
                        if let Ok(Some(ServerControl::Welcome {
                            auto_attached_tab_id,
                            ..
                        })) = other.parse_server_control()
                        {
                            attached_tab_id = auto_attached_tab_id;
                        }
                    }
                }
            }
        }
    }
    let tab_id = attached_tab_id.expect("Hello with initial_attach_size must auto-attach tab");
    assert!(saw_ready, "expected SnapshotChunk(Ready) on zero-RTT auto-attach");

    // Verify server inbound decode_wire_packet handles a batched client packet (2 Pings in 1 msg).
    let ping1 = WireFrame::client_control(&ClientControl::Ping { nonce: 101 }).unwrap();
    let ping2 = WireFrame::client_control(&ClientControl::Ping { nonce: 102 }).unwrap();
    let ping_batch = encode_wire_packet(&[ping1, ping2], false).expect("encode ping batch");
    ws_stream
        .send(Message::Binary(ping_batch))
        .await
        .expect("send batched pings");

    let mut pongs = Vec::new();
    let ping_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while pongs.len() < 2 && tokio::time::Instant::now() < ping_deadline {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .expect("pong timeout")
            .expect("pong item")
            .expect("pong ok");
        if let Message::Binary(bytes) = msg {
            for frame in decode_wire_packet(&bytes).expect("decode pong packet") {
                if let Ok(Some(ServerControl::Pong { nonce })) = frame.parse_server_control()
                    && (nonce == 101 || nonce == 102)
                {
                    pongs.push(nonce);
                }
            }
        }
    }
    assert_eq!(pongs, vec![101, 102], "batched inbound Ping frames must be processed in order");

    // Inject a 24-chunk compressible PtyOutput burst and verify compressed WS packets + monotonic seq.
    let repeat_pad = "X".repeat(512);
    let mut expected_raw_bytes = 0usize;
    for i in 0..24usize {
        let payload = format!("BURST-{i:02}:{repeat_pad}\r\n");
        expected_raw_bytes += payload.len();
        assert!(mgr.inject_tab_output(&tab_id, payload.into_bytes()));
    }

    let mut saw_compressed_packet = false;
    let mut total_wire_bytes = 0usize;
    let mut prev_seq: Option<u64> = None;
    let mut collected = String::new();
    let burst_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !collected.contains("BURST-23:") && tokio::time::Instant::now() < burst_deadline {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .expect("burst WS timeout")
            .expect("burst WS item")
            .expect("burst WS ok");
        if let Message::Binary(bytes) = msg {
            if bytes.first().copied() == Some(TAG_COMPRESSED_DEFLATE) {
                saw_compressed_packet = true;
            }
            let frames = decode_wire_packet(&bytes).expect("decode burst wire packet");
            let mut has_burst_pty = false;
            for frame in frames {
                match frame {
                    WireFrame::PtyOutput {
                        tab_id: tid,
                        seq,
                        data,
                    } if tid == tab_id => {
                        if let Some(prev) = prev_seq {
                            assert_eq!(
                                seq,
                                prev + 1,
                                "PtyOutput seq must be strictly consecutive without gaps"
                            );
                        }
                        prev_seq = Some(seq);
                        let s = String::from_utf8_lossy(&data);
                        if s.contains("BURST-") {
                            has_burst_pty = true;
                        }
                        collected.push_str(&s);
                    }
                    WireFrame::PtyResizeEvent {
                        tab_id: tid, seq, ..
                    } if tid == tab_id => {
                        if let Some(prev) = prev_seq {
                            assert_eq!(seq, prev + 1);
                        }
                        prev_seq = Some(seq);
                    }
                    _ => {}
                }
            }
            if has_burst_pty {
                total_wire_bytes += bytes.len();
            }
        }
    }
    assert!(
        collected.contains("BURST-00:") && collected.contains("BURST-23:"),
        "all 24 PtyOutput burst chunks must be delivered cleanly"
    );
    assert!(
        saw_compressed_packet,
        "server WS writer must emit TAG_COMPRESSED_DEFLATE (0x80) for compressible PtyOutput burst"
    );
    assert!(
        total_wire_bytes < expected_raw_bytes / 2,
        "expected compressed WS burst ({total_wire_bytes} B) to be < 50% of raw payload ({expected_raw_bytes} B)"
    );

    mgr.shutdown_async().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_daemon_shutdown_broadcasts_server_shutting_down_to_remote_ws_before_close() {
    let dir = TempDirGuard::new("daemon-shutdown-broadcast");
    let mut opts = dir.opts();
    opts.enable_remote_http = false;
    opts.enable_cloudflare_tunnel = false;
    std::fs::write(
        &opts.config_path,
        format!("[remote]\nenabled = true\npassword = \"{VALID_PASSWORD}\"\nport = 0\n"),
    )
    .expect("write config.toml");

    let mgr = ServerManager::new(opts.clone()).expect("ServerManager::new");
    let mut cfg = mgr.config().remote;
    cfg.port = 0;
    mgr.rebind_remote_http(&cfg).await;
    let addr: SocketAddr = mgr
        .status_snapshot()
        .remote_listen_addr
        .expect("bound remote addr")
        .parse()
        .expect("parse remote addr");

    let server_mgr = Arc::clone(&mgr);
    let server_opts = opts.clone();
    let server_task = tokio::spawn(async move {
        run_server_with_manager(server_mgr, server_opts).await
    });

    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !is_local_server_running(&opts.state_dir) {
        assert!(
            tokio::time::Instant::now() < ready_deadline,
            "local IPC server failed to become ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 1. Connect real remote WS client and complete Hello.
    let ws_req = build_ws_request(addr, &[(REMOTE_PASSWORD_HEADER, VALID_PASSWORD)]);
    let (mut ws_stream, _) = connect_async(ws_req).await.expect("connect remote WS");
    let remote_hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind: ClientKind::RemoteDesktop,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: true,
        initial_attach_size: None,
    })
    .unwrap();
    ws_stream
        .send(Message::Binary(try_encode_frame(&remote_hello).unwrap()))
        .await
        .expect("send remote Hello");

    let mut saw_remote_welcome = false;
    let mut saw_remote_state = false;
    let init_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !(saw_remote_welcome && saw_remote_state)
        && tokio::time::Instant::now() < init_deadline
    {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .expect("remote init timeout")
            .expect("remote init item")
            .expect("remote init ok");
        if let Message::Binary(bytes) = msg {
            for frame in decode_wire_packet(&bytes).expect("decode remote init") {
                match frame.parse_server_control().ok().flatten() {
                    Some(ServerControl::Welcome { .. }) => saw_remote_welcome = true,
                    Some(ServerControl::StateSnapshot { .. }) => saw_remote_state = true,
                    _ => {}
                }
            }
        }
    }
    assert!(saw_remote_welcome && saw_remote_state);
    assert_eq!(mgr.remote_client_count(), 1);

    // 2. Connect a passive local IPC client over an in-memory duplex stream.
    let (mut ipc_client, ipc_server) = tokio::io::duplex(64 * 1024);
    let ipc_mgr = Arc::clone(&mgr);
    let ipc_task = tokio::spawn(async move {
        ipc_mgr.handle_client_connection(ipc_server, true, None).await;
    });
    let local_hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind: ClientKind::LocalDesktop,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: false,
        initial_attach_size: None,
    })
    .unwrap();
    write_ipc_frame(&mut ipc_client, &local_hello)
        .await
        .expect("send local IPC Hello");
    let _ = tokio::time::timeout(Duration::from_secs(2), read_ipc_frame(&mut ipc_client))
        .await
        .expect("local Welcome timeout")
        .expect("local Welcome ok")
        .expect("local Welcome frame");
    let _ = tokio::time::timeout(Duration::from_secs(2), read_ipc_frame(&mut ipc_client))
        .await
        .expect("local StateSnapshot timeout")
        .expect("local StateSnapshot ok")
        .expect("local StateSnapshot frame");

    // 3. Trigger graceful daemon shutdown over real local IPC (Quit & Stop Server path).
    let stop_reply = send_server_admin_cmd(&opts.state_dir, ClientControl::ShutdownServer)
        .await
        .expect("ShutdownServer over local IPC");
    assert!(matches!(stop_reply, ServerControl::Pong { .. }));

    // 4. Remote WS MUST receive ServerShuttingDown { reason: "host_stopped" } BEFORE Close 1001!
    let mut shutdown_reason: Option<String> = None;
    let mut close_code: Option<CloseCode> = None;
    let ws_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < ws_deadline {
        match tokio::time::timeout(Duration::from_secs(2), ws_stream.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => {
                for frame in decode_wire_packet(&bytes).expect("decode shutdown packet") {
                    if let Ok(Some(ServerControl::ServerShuttingDown { reason })) =
                        frame.parse_server_control()
                    {
                        assert!(
                            close_code.is_none(),
                            "ServerShuttingDown must arrive BEFORE WS Close"
                        );
                        shutdown_reason = Some(reason);
                    }
                }
            }
            Ok(Some(Ok(Message::Close(Some(cf))))) => {
                close_code = Some(cf.code);
                break;
            }
            Ok(Some(Ok(Message::Close(None)))) | Ok(None) => break,
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(_))) => break,
            Err(_) => break,
        }
    }
    assert_eq!(
        shutdown_reason.as_deref(),
        Some("host_stopped"),
        "remote WS must receive ServerShuttingDown(host_stopped) before close"
    );
    assert_eq!(
        close_code,
        Some(CloseCode::Away),
        "remote WS must receive CloseCode::Away (1001) after ServerShuttingDown"
    );

    // 5. Passive local IPC client MUST NOT receive ServerShuttingDown (clean EOF only).
    let mut local_saw_shutting_down = false;
    let local_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < local_deadline {
        match tokio::time::timeout(Duration::from_secs(2), read_ipc_frame(&mut ipc_client)).await {
            Ok(Ok(Some(frame))) => {
                if matches!(
                    frame.parse_server_control().ok().flatten(),
                    Some(ServerControl::ServerShuttingDown { .. })
                ) {
                    local_saw_shutting_down = true;
                }
            }
            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
        }
    }
    assert!(
        !local_saw_shutting_down,
        "local IPC clients must NOT receive ServerControl::ServerShuttingDown"
    );

    let _ = tokio::time::timeout(Duration::from_secs(3), ipc_task).await;
    let server_res = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server task must exit promptly")
        .expect("server task join");
    assert!(server_res.is_ok(), "server exited with error: {server_res:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_remote_access_disable_broadcasts_server_shutting_down_remote_disabled() {
    let dir = TempDirGuard::new("remote-disable-broadcast");
    let free_port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve free loopback port");
        probe.local_addr().expect("probe local_addr").port()
    };
    let mut opts = dir.opts();
    opts.enable_remote_http = true;
    opts.enable_cloudflare_tunnel = false;
    std::fs::write(
        &opts.config_path,
        format!("[remote]\nenabled = true\npassword = \"{VALID_PASSWORD}\"\nport = {free_port}\n"),
    )
    .expect("write initial config.toml");

    let mgr = ServerManager::new(opts.clone()).expect("ServerManager::new");
    mgr.start_remote_services().await;
    let addr: SocketAddr = mgr
        .status_snapshot()
        .remote_listen_addr
        .expect("remote_listen_addr populated")
        .parse()
        .expect("parse remote_listen_addr");

    // 1. Connect a cookie-authenticated Web WS client (exercises Carbon Fix #5 Close 1001 vs 1008).
    let origin = format!("http://{addr}");
    let (login_status, login_headers, _) = send_http(
        addr,
        Method::POST,
        "/_remote/login",
        &[("origin", &origin), ("content-type", "application/json")],
        format!(r#"{{"password":"{VALID_PASSWORD}"}}"#),
    )
    .await;
    assert_eq!(login_status, StatusCode::OK);
    let cookie_pair = extract_cookie_pair_from_set_cookie(&login_headers);

    let web_req = build_ws_request(addr, &[("Origin", &origin), ("Cookie", &cookie_pair)]);
    let (mut ws_web, _) = connect_async(web_req).await.expect("connect Web WS");
    let web_hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind: ClientKind::Web,
        vt_build_id: Some("web-xterm".to_string()),
        supports_snapshot: false,
        dark: Some(true),
        supports_compression: true,
        initial_attach_size: None,
    })
    .unwrap();
    ws_web
        .send(Message::Binary(try_encode_frame(&web_hello).unwrap()))
        .await
        .expect("send Web Hello");

    // 2. Connect a password-header RemoteDesktop WS client.
    let desktop_req = build_ws_request(addr, &[(REMOTE_PASSWORD_HEADER, VALID_PASSWORD)]);
    let (mut ws_desktop, _) = connect_async(desktop_req)
        .await
        .expect("connect RemoteDesktop WS");
    let desktop_hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind: ClientKind::RemoteDesktop,
        vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
        supports_snapshot: true,
        dark: Some(true),
        supports_compression: true,
        initial_attach_size: None,
    })
    .unwrap();
    ws_desktop
        .send(Message::Binary(try_encode_frame(&desktop_hello).unwrap()))
        .await
        .expect("send RemoteDesktop Hello");

    // Drain initial Welcome + StateSnapshot on both WS sessions.
    for ws in [&mut ws_web, &mut ws_desktop] {
        let mut got_welcome = false;
        let mut got_state = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !(got_welcome && got_state) && tokio::time::Instant::now() < deadline {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .expect("WS init timeout")
                .expect("WS init item")
                .expect("WS init ok");
            if let Message::Binary(bytes) = msg {
                for frame in decode_wire_packet(&bytes).expect("decode init packet") {
                    match frame.parse_server_control().ok().flatten() {
                        Some(ServerControl::Welcome { .. }) => got_welcome = true,
                        Some(ServerControl::StateSnapshot { .. }) => got_state = true,
                        _ => {}
                    }
                }
            }
        }
        assert!(got_welcome && got_state);
    }
    assert_eq!(mgr.remote_client_count(), 2);

    // 3. Toggle remote.enabled = false and trigger reload_config().
    std::fs::write(
        &opts.config_path,
        format!("[remote]\nenabled = false\npassword = \"{VALID_PASSWORD}\"\nport = {free_port}\n"),
    )
    .expect("write disabled config.toml");
    mgr.reload_config().await;

    // 4. Both Web (cookie) and RemoteDesktop clients MUST receive
    //    ServerShuttingDown { reason: "remote_disabled" } + CloseCode::Away (1001), NEVER 1008!
    for (label, ws) in [("web", &mut ws_web), ("remote_desktop", &mut ws_desktop)] {
        let mut reason_seen: Option<String> = None;
        let mut close_code: Option<CloseCode> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
                Ok(Some(Ok(Message::Binary(bytes)))) => {
                    for frame in decode_wire_packet(&bytes).expect("decode remote_disabled packet") {
                        if let Ok(Some(ServerControl::ServerShuttingDown { reason })) =
                            frame.parse_server_control()
                        {
                            assert!(
                                close_code.is_none(),
                                "{label}: ServerShuttingDown must arrive before WS Close"
                            );
                            reason_seen = Some(reason);
                        }
                    }
                }
                Ok(Some(Ok(Message::Close(Some(cf))))) => {
                    close_code = Some(cf.code);
                    break;
                }
                Ok(Some(Ok(Message::Close(None)))) | Ok(None) => break,
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(_))) => break,
                Err(_) => break,
            }
        }
        assert_eq!(
            reason_seen.as_deref(),
            Some("remote_disabled"),
            "{label}: must receive ServerShuttingDown(remote_disabled)"
        );
        assert_eq!(
            close_code,
            Some(CloseCode::Away),
            "{label}: Remote Access: Off must send CloseCode::Away (1001), never CloseCode::Policy (1008)"
        );
    }

    assert_eq!(mgr.remote_client_count(), 0);
    assert_eq!(mgr.status_snapshot().remote_listen_addr, None);
    assert!(!mgr.auth_guard().has_valid_password());

    // 5. Pin Carbon Fix #5 directly in worst-case race: even if AuthGuard clears password BEFORE
    //    select_server_close_frame runs on a graceful_shutdown client, close code stays 1001 Away!
    mgr.auth_guard().update_password(VALID_PASSWORD);
    let race_tok = mgr.auth_guard().issue_session().expect("issue session");
    let (race_cid, race_outbound) = mgr.register_client(false, Some(race_tok.clone()));
    assert_eq!(mgr.notify_remote_clients_shutdown("remote_disabled"), 1);
    assert_eq!(
        mgr.remote_client_count(),
        1,
        "notify_remote_clients_shutdown must NOT remove clients from self.clients"
    );
    mgr.auth_guard().update_password("");
    assert!(!mgr.auth_guard().validate_session(&race_tok));
    let race_close = select_server_close_frame(&race_outbound, &mgr, Some(&race_tok), true);
    assert_eq!(
        race_close.code,
        CloseCode::Away,
        "graceful_shutdown must emit CloseCode::Away (1001) even after auth_guard clears session"
    );
    mgr.disconnect_client(race_cid);

    mgr.shutdown_async().await;
}
