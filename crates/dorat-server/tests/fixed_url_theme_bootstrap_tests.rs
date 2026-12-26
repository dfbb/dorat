use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dorat_core::fixed_url::{
    DEFAULT_MQTT_BROKER_TLS_ADDR, LIVECODES_GH_PAGES_SANDBOX_ORIGIN, LIVECODES_SANDBOX_ORIGIN,
};
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ServerControl, WireFrame, decode_wire_packet,
    try_encode_frame,
};
use dorat_server::web_assets::{serve_embedded_asset, serve_web_asset_from_dir};
use dorat_server::{
    AnnouncementChannel, ServerManager, ServerOpts, ServerTunnelOrigin,
    is_allowed_bootstrap_origin, spawn_remote_http,
};
use dorat_tunnel::{
    TunnelHttpRequest, TunnelOrigin, TunnelWsDecision, TunnelWsRequest,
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

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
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

#[tokio::test]
#[ignore = "requires live internet access to broker.emqx.io"]
async fn test_live_emqx_mqtt5_e2e_publish_and_browser_fallback() {
    use dorat_core::fixed_url::FixedUrlIdentity;
    use dorat_server::{AnnouncementTarget, Mqtt5TlsChannel};
    use std::process::{Command, Stdio};

    let id = FixedUrlIdentity::generate().expect("generate ephemeral identity");
    let channel = Mqtt5TlsChannel::new(DEFAULT_MQTT_BROKER_TLS_ADDR, Duration::from_secs(15));

    // 1. Start the real persistent MQTTS responder on broker.emqx.io:8883 (using webpki-roots).
    let (target_tx, target_rx) = watch::channel(Some(AnnouncementTarget {
        public_url: "https://emqx-live-smoke.tunl.online".to_string(),
        provider: "tunl.online".to_string(),
    }));
    let responder_fut = channel
        .run_responder(id.clone(), target_rx)
        .expect("Mqtt5TlsChannel provides live responder");
    let responder_handle = tokio::spawn(responder_fut);

    // Also verify retained MQTTS publish to broker.emqx.io:8883 succeeds cleanly.
    let ann = id
        .sign_announcement(
            "https://emqx-live-smoke.tunl.online",
            "tunl.online",
            unix_now_secs(),
        )
        .expect("sign announcement");
    channel
        .publish_retained(&id.mqtt_topic(), serde_json::to_string(&ann).unwrap().as_bytes(), 60)
        .await
        .expect("live MQTTS publish to broker.emqx.io:8883");

    // Allow responder to complete TLS handshake + SUBSCRIBE .../req on broker.emqx.io:8883.
    tokio::time::sleep(Duration::from_millis(1200)).await;

    // 2. Run the extracted web/bootstrap/bootstrap.js asset in Node.js with ntfy2.com simulated
    //    unreachable, using Node's real WebSocket to connect to wss://broker.emqx.io:8084/mqtt!
    let cfg_json = serde_json::json!({
        "topicId": id.topic_id,
        "publicKeyB64": id.ed25519_public_key_b64,
        "ntfyBase": "https://ntfy2.com",
        "mqttWss": dorat_core::fixed_url::DEFAULT_MQTT_WSS_URL,
    })
    .to_string();
    let bootstrap_js_owned =
        include_str!("../../../web/bootstrap/bootstrap.js").replace("__DORAT_CFG_JSON__", &cfg_json);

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
    let _ = channel.publish_retained(&id.mqtt_topic(), b"", 1).await;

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

/// Thin wire smoke test verifying Hyper TCP, Cloudflare, and SSH origin adapters delegate
/// LiveCodes bootstrap requests cleanly to `RemoteRequestPipeline` (full matrix lives in `http::tests`).
#[tokio::test]
async fn test_bootstrap_wire_smoke_local_tcp_and_tunnels() {
    let dir = TestDir::new("bootstrap-wire-smoke");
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
    let sandbox = LIVECODES_SANDBOX_ORIGIN;
    let login_body = serde_json::json!({ "password": VALID_PASSWORD }).to_string();

    // Hyper TCP adapter: bootstrap login + subprotocol WS upgrade echoing dorat.v1.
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
    let tcp_tok = serde_json::from_slice::<serde_json::Value>(&body_bs).unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();
    let (mut tcp_ws, tcp_resp) = connect_async(build_ws_request(
        &format!("ws://{addr}/ws"),
        &[
            ("Origin", sandbox),
            ("Sec-WebSocket-Protocol", &format!("dorat.v1, dorat.token.{tcp_tok}")),
        ],
    ))
    .await
    .expect("bootstrap TCP WS connect");
    assert_eq!(
        tcp_resp
            .headers()
            .get(header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|v| v.to_str().ok()),
        Some("dorat.v1")
    );
    let _ = tcp_ws.close(None).await;

    // CloudflareTunnel & SshTunnel adapters via ServerTunnelOrigin.
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let origin = Arc::new(ServerTunnelOrigin::new(
        Arc::clone(&mgr),
        shutdown_rx,
        Arc::new(AtomicBool::new(false)),
    ));

    let mut cf_login_hdrs = HeaderMap::new();
    cf_login_hdrs.insert(header::ORIGIN, HeaderValue::from_static(sandbox));
    cf_login_hdrs.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    cf_login_hdrs.insert("x-dorat-bootstrap", HeaderValue::from_static("1"));
    let cf_resp = origin
        .handle_http(TunnelHttpRequest {
            public_hostname: "demo.trycloudflare.com".to_string(),
            method: Method::POST,
            uri: Uri::from_static("/_remote/login"),
            headers: cf_login_hdrs,
            body: Bytes::from(login_body.clone()),
        })
        .await;
    assert_eq!(cf_resp.status, StatusCode::OK);
    let cf_tok = serde_json::from_slice::<serde_json::Value>(&cf_resp.body).unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();

    let mut cf_ws_hdrs = HeaderMap::new();
    cf_ws_hdrs.insert(header::ORIGIN, HeaderValue::from_static(sandbox));
    cf_ws_hdrs.insert(header::SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
    cf_ws_hdrs.insert(header::SEC_WEBSOCKET_KEY, HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="));
    cf_ws_hdrs.insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_str(&format!("dorat.v1, dorat.token.{cf_tok}")).unwrap(),
    );
    match origin
        .handle_websocket(TunnelWsRequest {
            public_hostname: "demo.trycloudflare.com".to_string(),
            method: Method::GET,
            uri: Uri::from_static("/ws"),
            headers: cf_ws_hdrs,
        })
        .await
    {
        TunnelWsDecision::Accept { response, .. } => {
            assert_eq!(response.status, StatusCode::SWITCHING_PROTOCOLS);
            assert_eq!(
                response.headers.get(header::SEC_WEBSOCKET_PROTOCOL).and_then(|v| v.to_str().ok()),
                Some("dorat.v1")
            );
        }
        TunnelWsDecision::Reject(r) => panic!("expected Accept over CloudflareTunnel, got {}", r.status),
    }

    let ssh_host = "demo.tunnl.gg";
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
        .body(Full::new(Bytes::from(login_body)))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let ssh_tok = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_string();

    let (c_ws, s_ws) = tokio::io::duplex(64 * 1024);
    let o_ws = Arc::clone(&origin);
    tokio::spawn(async move {
        o_ws.serve_http1_stream(ssh_host.to_string(), Box::new(s_ws)).await;
    });
    let (mut ws, ws_resp) = client_async(
        build_ws_request(
            &format!("ws://{ssh_host}/ws"),
            &[
                ("Origin", sandbox),
                ("Sec-WebSocket-Protocol", &format!("dorat.v1, dorat.token.{ssh_tok}")),
            ],
        ),
        c_ws,
    )
    .await
    .expect("SSH WS connect");
    assert_eq!(
        ws_resp.headers().get(header::SEC_WEBSOCKET_PROTOCOL).and_then(|v| v.to_str().ok()),
        Some("dorat.v1")
    );
    ws.send(Message::Binary(try_encode_frame(&make_hello_frame(ClientKind::Web)).unwrap()))
        .await
        .unwrap();
    let frame_msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Binary(bin) = frame_msg else {
        panic!("expected binary Welcome frame");
    };
    assert!(decode_wire_packet(&bin).unwrap().iter().any(|f| matches!(
        f,
        WireFrame::ControlJson(raw)
            if matches!(serde_json::from_str::<ServerControl>(raw), Ok(ServerControl::Welcome { is_local: false, theme: Some(_), .. }))
    )));

    handle.shutdown();
    mgr.shutdown_async().await;
}

#[test]
fn test_bootstrap_assets_excluded_from_embedded_and_disk_serving() {
    let repo_web_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../web");
    for path in [
        "/bootstrap/bootstrap.css",
        "/bootstrap/bootstrap.html",
        "/bootstrap/bootstrap.js",
    ] {
        assert!(
            serve_embedded_asset(path, false).is_none(),
            "bootstrap asset must not be embedded as standalone static file: {path}"
        );
        assert!(
            serve_embedded_asset(path, true).is_none(),
            "gzipped bootstrap asset must not be embedded as standalone static file: {path}"
        );
        assert!(
            serve_web_asset_from_dir(&repo_web_dir, path).is_none(),
            "DORAT_WEB_DIR must never serve bootstrap asset: {path}"
        );
    }
}
