//! Single-port HTTP/1.1 + WebSocket remote entry for `dorat server`.
//!
//! The server never terminates TLS directly (`is_direct_tls` is always `false`);
//! external HTTPS/WSS is provided via loopback reverse proxies (Cloudflare Tunnel,
//! Nginx, Caddy) configured through `remote.trusted_proxy` and
//! `remote.trusted_proxy_cidrs`.

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use dorat_core::config::RemoteConfig;
use dorat_core::protocol::{
    ClientControl, ClientKind, MAX_FRAME_LEN, WireFrame, decode_frame, try_encode_frame,
};
use dorat_core::security::{
    AuthResult, REMOTE_PASSWORD_HEADER, SecurityError, TrustedProxy, extract_session_cookie,
    format_clear_session_cookie, format_session_cookie, is_loopback_ip, parse_cidrs,
    validate_password_strength, validate_remote_bind_addr,
};
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, Role, WebSocketConfig};

use crate::manager::ServerManager;
use crate::session::ClientOutbound;
use crate::web_assets::serve_web_asset;

const MAX_LOGIN_BODY_BYTES: usize = 4096;
const WS_CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);
const WS_WRITER_JOIN_TIMEOUT: Duration = Duration::from_secs(1);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const IS_DIRECT_TLS: bool = false;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("remote HTTP/WS access is disabled in configuration")]
    Disabled,
    #[error("security policy rejected remote HTTP configuration: {0}")]
    Security(#[from] SecurityError),
    #[error("failed to bind remote HTTP listener: {0}")]
    Bind(#[from] std::io::Error),
    #[error("remote HTTP/WS listener unavailable: {0}")]
    Unavailable(String),
}

/// Handle controlling the lifetime of a bound remote HTTP/WebSocket listener.
pub struct RemoteHttpHandle {
    listen_addr: String,
    bound_addr: SocketAddr,
    shutdown_tx: Option<watch::Sender<bool>>,
    http_shutting_down: Arc<AtomicBool>,
}

impl RemoteHttpHandle {
    pub fn new(bound_addr: SocketAddr, shutdown_tx: watch::Sender<bool>) -> Self {
        Self::with_shutdown_flag(bound_addr, shutdown_tx, Arc::new(AtomicBool::new(false)))
    }

    pub fn with_shutdown_flag(
        bound_addr: SocketAddr,
        shutdown_tx: watch::Sender<bool>,
        http_shutting_down: Arc<AtomicBool>,
    ) -> Self {
        Self {
            listen_addr: bound_addr.to_string(),
            bound_addr,
            shutdown_tx: Some(shutdown_tx),
            http_shutting_down,
        }
    }

    /// Returns the formatted bound address string (`host:port`) for status reporting.
    pub fn listen_addr(&self) -> &str {
        &self.listen_addr
    }

    /// Returns the actual bound `SocketAddr` (resolving ephemeral port `0`).
    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    /// Marks this HTTP listener as shutting down/rebinding so active WebSockets close with
    /// `CloseCode::Away (1001)` rather than `CloseCode::Policy (1008)`.
    pub fn mark_shutting_down(&self) {
        self.http_shutting_down.store(true, Ordering::Release);
    }

    /// Signals the HTTP/WS accept loop and active connections to shut down.
    pub fn shutdown(mut self) {
        self.http_shutting_down.store(true, Ordering::Release);
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

impl Drop for RemoteHttpHandle {
    fn drop(&mut self) {
        self.http_shutting_down.store(true, Ordering::Release);
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

/// Intentionally does NOT implement `Debug` so raw passwords can never leak to logs.
#[derive(Deserialize)]
struct LoginRequest {
    password: String,
}

#[derive(Debug, Clone)]
enum WsAuth {
    RemoteDesktop,
    Web { session_token: String },
}

impl WsAuth {
    fn client_kind(&self) -> ClientKind {
        match self {
            Self::RemoteDesktop => ClientKind::RemoteDesktop,
            Self::Web { .. } => ClientKind::Web,
        }
    }

    fn session_token(&self) -> Option<String> {
        match self {
            Self::RemoteDesktop => None,
            Self::Web { session_token } => Some(session_token.clone()),
        }
    }
}

struct RequestSecurityContext {
    peer_ip: IpAddr,
    client_ip: IpAddr,
    origin_valid: bool,
    is_https: bool,
    session_cookie: Option<String>,
}

/// Validates `RemoteConfig` against all security policies and starts the single-port
/// HTTP/1.1 + WebSocket server bound to `(cfg.bind_addr, cfg.port)`.
pub async fn spawn_remote_http(
    cfg: &RemoteConfig,
    manager: Arc<ServerManager>,
) -> Result<RemoteHttpHandle, HttpError> {
    if !cfg.enabled {
        return Err(HttpError::Disabled);
    }

    validate_password_strength(&cfg.password)?;
    let bind_ip = validate_remote_bind_addr(&cfg.bind_addr, cfg.allow_insecure_http)?;
    let trusted_proxy = TrustedProxy::parse(&cfg.trusted_proxy)?;
    let trusted_cidrs = parse_cidrs(&cfg.trusted_proxy_cidrs)?;

    if !is_loopback_ip(bind_ip) && cfg.allow_insecure_http {
        tracing::warn!(
            bind_addr = %cfg.bind_addr,
            port = cfg.port,
            "binding plaintext HTTP/WS on non-loopback address because remote.allow_insecure_http = true"
        );
    }

    // Keep ServerManager's shared AuthGuard synchronized with `cfg` without clearing
    // valid sessions unnecessarily during listener-only rebinds (e.g. port changes).
    let auth = manager.auth_guard();
    auth.update_proxy_policy(trusted_proxy, trusted_cidrs);
    if !auth.has_valid_password() || manager.config().remote.password != cfg.password {
        auth.update_password(&cfg.password);
    }

    let listener = TcpListener::bind((bind_ip, cfg.port))
        .await
        .map_err(HttpError::Bind)?;
    let bound_addr = listener.local_addr().map_err(HttpError::Bind)?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let accept_shutdown_tx = shutdown_tx.clone();
    let http_shutting_down = Arc::new(AtomicBool::new(false));
    let accept_http_shutting_down = Arc::clone(&http_shutting_down);

    tokio::spawn(async move {
        run_accept_loop(
            listener,
            manager,
            accept_shutdown_tx,
            shutdown_rx,
            accept_http_shutting_down,
        )
        .await;
    });

    Ok(RemoteHttpHandle::with_shutdown_flag(
        bound_addr,
        shutdown_tx,
        http_shutting_down,
    ))
}

async fn run_accept_loop(
    listener: TcpListener,
    manager: Arc<ServerManager>,
    shutdown_tx: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
    http_shutting_down: Arc<AtomicBool>,
) {
    let mut conn_tasks: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                http_shutting_down.store(true, Ordering::Release);
                break;
            }
            _ = manager.shutdown_notified() => {
                http_shutting_down.store(true, Ordering::Release);
                let _ = shutdown_tx.send(true);
                break;
            }
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, peer_addr)) => {
                        let _ = stream.set_nodelay(true);
                        let mgr = Arc::clone(&manager);
                        let conn_shutdown = shutdown_rx.clone();
                        let conn_http_shutting_down = Arc::clone(&http_shutting_down);
                        conn_tasks.spawn(async move {
                            serve_tcp_connection(
                                stream,
                                peer_addr,
                                mgr,
                                conn_shutdown,
                                conn_http_shutting_down,
                            )
                            .await;
                        });
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "remote HTTP accept error");
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        }
        while conn_tasks.try_join_next().is_some() {}
    }

    drop(listener);
    let deadline = tokio::time::Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
    while !conn_tasks.is_empty() {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            conn_tasks.abort_all();
            break;
        }
        if tokio::time::timeout(deadline - now, conn_tasks.join_next())
            .await
            .is_err()
        {
            conn_tasks.abort_all();
            break;
        }
    }
}

async fn serve_tcp_connection(
    stream: tokio::net::TcpStream,
    peer_addr: SocketAddr,
    manager: Arc<ServerManager>,
    mut shutdown_rx: watch::Receiver<bool>,
    http_shutting_down: Arc<AtomicBool>,
) {
    let io = TokioIo::new(stream);
    let peer_ip = peer_addr.ip();
    let svc_mgr = Arc::clone(&manager);
    let svc_shutdown = shutdown_rx.clone();
    let svc_http_shutting_down = Arc::clone(&http_shutting_down);

    let service = service_fn(move |req: Request<Incoming>| {
        let mgr = Arc::clone(&svc_mgr);
        let ws_shutdown = svc_shutdown.clone();
        let ws_http_shutting_down = Arc::clone(&svc_http_shutting_down);
        async move {
            Ok::<Response<Full<Bytes>>, Infallible>(
                handle_http_request(req, peer_ip, mgr, ws_shutdown, ws_http_shutting_down).await,
            )
        }
    });

    let mut builder = http1::Builder::new();
    builder.keep_alive(true);
    let conn = builder.serve_connection(io, service).with_upgrades();
    let mut conn = pin!(conn);

    tokio::select! {
        res = conn.as_mut() => {
            if let Err(e) = res {
                tracing::debug!(peer = %peer_addr, error = %e, "remote HTTP connection closed with error");
            }
        }
        _ = wait_for_shutdown(&mut shutdown_rx) => {
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(Duration::from_millis(250), conn.as_mut()).await;
        }
    }
}

async fn handle_http_request(
    req: Request<Incoming>,
    peer_ip: IpAddr,
    manager: Arc<ServerManager>,
    shutdown_rx: watch::Receiver<bool>,
    http_shutting_down: Arc<AtomicBool>,
) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let sec = extract_security_context(req.headers(), peer_ip, &manager);

    match path.as_str() {
        "/_remote/status" => handle_remote_status(&method, &sec, &manager),
        "/_remote/login" => handle_remote_login(req, &method, &sec, &manager).await,
        "/_remote/logout" => handle_remote_logout(&method, &sec, &manager),
        "/ws" => handle_ws_upgrade(req, &method, &sec, manager, shutdown_rx, http_shutting_down),
        p if p.starts_with("/_remote/") => {
            json_error_response(StatusCode::NOT_FOUND, "unknown remote endpoint")
        }
        _ => handle_static_asset(&method, &path, req.headers()),
    }
}

fn extract_security_context(
    headers: &HeaderMap,
    peer_ip: IpAddr,
    manager: &ServerManager,
) -> RequestSecurityContext {
    let auth = manager.auth_guard();

    let cf_connecting_ip = single_header_str_by_name(headers, "cf-connecting-ip").ok().flatten();
    let x_forwarded_for = joined_header(headers, "x-forwarded-for");
    let x_forwarded_host = joined_header(headers, "x-forwarded-host");
    let x_forwarded_proto = joined_header(headers, "x-forwarded-proto");

    let client_ip =
        auth.extract_client_ip(peer_ip, cf_connecting_ip, x_forwarded_for.as_deref());
    let is_https = auth.is_https_request(IS_DIRECT_TLS, peer_ip, x_forwarded_proto.as_deref());

    let origin_valid = match (
        single_header_str(headers, &header::ORIGIN),
        single_header_str(headers, &header::HOST),
    ) {
        (Ok(origin), Ok(host)) => auth.validate_origin(
            origin,
            host,
            x_forwarded_host.as_deref(),
            x_forwarded_proto.as_deref(),
            IS_DIRECT_TLS,
            peer_ip,
        ),
        _ => false,
    };

    let session_cookie = joined_cookie_header(headers).and_then(|c| extract_session_cookie(&c));

    RequestSecurityContext {
        peer_ip,
        client_ip,
        origin_valid,
        is_https,
        session_cookie,
    }
}

fn handle_remote_status(
    method: &Method,
    sec: &RequestSecurityContext,
    manager: &ServerManager,
) -> Response<Full<Bytes>> {
    if method != Method::GET {
        return method_not_allowed("GET");
    }
    let authenticated = sec
        .session_cookie
        .as_deref()
        .is_some_and(|tok| manager.auth_guard().validate_session(tok));
    let body = format!("{{\"authenticated\":{authenticated}}}");
    json_response(StatusCode::OK, body)
}

async fn handle_remote_login(
    req: Request<Incoming>,
    method: &Method,
    sec: &RequestSecurityContext,
    manager: &ServerManager,
) -> Response<Full<Bytes>> {
    if method != Method::POST {
        return method_not_allowed("POST");
    }
    if !sec.origin_valid {
        tracing::debug!(peer_ip = %sec.peer_ip, "rejected /_remote/login due to invalid or missing Origin");
        return json_error_response(StatusCode::FORBIDDEN, "forbidden origin");
    }

    let collected = match Limited::new(req.into_body(), MAX_LOGIN_BODY_BYTES)
        .collect()
        .await
    {
        Ok(c) => c.to_bytes(),
        Err(_) => {
            return json_error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "login request body too large",
            );
        }
    };

    let payload: LoginRequest = match serde_json::from_slice(&collected) {
        Ok(p) => p,
        Err(_) => {
            return json_error_response(StatusCode::BAD_REQUEST, "invalid login JSON payload");
        }
    };

    let auth = manager.auth_guard();
    match auth.verify_password(sec.client_ip, &payload.password) {
        AuthResult::Allowed => {
            let token = match auth.issue_session() {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!(error = %e, "failed to issue remote session token");
                    return json_error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "failed to issue session",
                    );
                }
            };
            let cookie = format_session_cookie(&token, sec.is_https);
            let mut resp = json_response(StatusCode::OK, r#"{"ok":true}"#.to_string());
            if let Ok(val) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().insert(header::SET_COOKIE, val);
            }
            resp
        }
        AuthResult::InvalidPassword => {
            tracing::debug!(client_ip = %sec.client_ip, "rejected /_remote/login: invalid password");
            json_error_response(StatusCode::UNAUTHORIZED, "invalid password")
        }
        AuthResult::RateLimited { retry_after_secs } => {
            tracing::warn!(
                client_ip = %sec.client_ip,
                retry_after_secs,
                "rate-limited /_remote/login attempt"
            );
            rate_limited_response(retry_after_secs)
        }
    }
}

fn handle_remote_logout(
    method: &Method,
    sec: &RequestSecurityContext,
    manager: &ServerManager,
) -> Response<Full<Bytes>> {
    if method != Method::POST {
        return method_not_allowed("POST");
    }
    if !sec.origin_valid {
        tracing::debug!(peer_ip = %sec.peer_ip, "rejected /_remote/logout due to invalid or missing Origin");
        return json_error_response(StatusCode::FORBIDDEN, "forbidden origin");
    }

    if let Some(ref token) = sec.session_cookie {
        manager.auth_guard().revoke_session(token);
        let kicked = manager.kick_remote_clients(Some(token));
        tracing::debug!(kicked, "logged out remote session and disconnected active WebSockets");
    }

    let clear_cookie = format_clear_session_cookie(sec.is_https);
    let mut resp = json_response(StatusCode::OK, r#"{"ok":true}"#.to_string());
    if let Ok(val) = HeaderValue::from_str(&clear_cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

fn handle_ws_upgrade(
    req: Request<Incoming>,
    method: &Method,
    sec: &RequestSecurityContext,
    manager: Arc<ServerManager>,
    shutdown_rx: watch::Receiver<bool>,
    http_shutting_down: Arc<AtomicBool>,
) -> Response<Full<Bytes>> {
    if method != Method::GET {
        return method_not_allowed("GET");
    }

    // Dual-path authentication:
    // 1. If X-Remote-Password header is present -> verify with rate limiting and NEVER fall back to Cookie!
    // 2. Otherwise -> require strict Origin + valid session Cookie.
    let ws_auth = if req.headers().contains_key(REMOTE_PASSWORD_HEADER) {
        let candidate = match single_header_str_by_name(req.headers(), REMOTE_PASSWORD_HEADER) {
            Ok(Some(pw)) => pw,
            // Duplicate or non-UTF-8 password headers must still fail auth + count against rate limits.
            _ => "",
        };
        match manager.auth_guard().verify_password(sec.client_ip, candidate) {
            AuthResult::Allowed => WsAuth::RemoteDesktop,
            AuthResult::InvalidPassword => {
                tracing::debug!(
                    client_ip = %sec.client_ip,
                    "rejected /ws X-Remote-Password: invalid password"
                );
                return json_error_response(StatusCode::UNAUTHORIZED, "invalid password");
            }
            AuthResult::RateLimited { retry_after_secs } => {
                tracing::warn!(
                    client_ip = %sec.client_ip,
                    retry_after_secs,
                    "rate-limited /ws X-Remote-Password attempt"
                );
                return rate_limited_response(retry_after_secs);
            }
        }
    } else {
        if !sec.origin_valid {
            tracing::debug!(peer_ip = %sec.peer_ip, "rejected cookie /ws due to invalid or missing Origin");
            return json_error_response(StatusCode::FORBIDDEN, "forbidden origin");
        }
        let Some(token) = sec.session_cookie.as_ref() else {
            return json_error_response(StatusCode::UNAUTHORIZED, "missing session cookie");
        };
        if !manager.auth_guard().validate_session(token) {
            return json_error_response(StatusCode::UNAUTHORIZED, "invalid or expired session");
        }
        WsAuth::Web {
            session_token: token.clone(),
        }
    };

    // Validate RFC 6455 upgrade headers.
    let ws_key = match validate_ws_upgrade_headers(req.headers()) {
        Some(key) => key.to_string(),
        None => {
            return json_error_response(StatusCode::BAD_REQUEST, "invalid websocket upgrade request");
        }
    };
    let accept_key = derive_accept_key(ws_key.as_bytes());

    // Register remote client BEFORE returning HTTP 101 so concurrent logout/password rotation
    // cannot miss this connection between handshake and task startup.
    let session_token = ws_auth.session_token();
    let (client_id, outbound) = manager.register_client(false, session_token.clone());

    if let Some(ref tok) = session_token
        && !manager.auth_guard().validate_session(tok)
    {
        manager.disconnect_client(client_id);
        return json_error_response(StatusCode::UNAUTHORIZED, "session revoked");
    }

    let upgrade_mgr = Arc::clone(&manager);
    tokio::spawn(async move {
        match hyper::upgrade::on(req).await {
            Ok(upgraded) => {
                let mut ws_cfg = WebSocketConfig::default();
                ws_cfg.max_message_size = Some(MAX_FRAME_LEN);
                ws_cfg.max_frame_size = Some(MAX_FRAME_LEN);

                let ws_stream =
                    WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(ws_cfg))
                        .await;
                drive_websocket_session(
                    ws_stream,
                    client_id,
                    outbound,
                    ws_auth,
                    upgrade_mgr,
                    shutdown_rx,
                    http_shutting_down,
                )
                .await;
            }
            Err(e) => {
                tracing::debug!(client_id, error = %e, "HTTP upgrade to WebSocket failed");
                upgrade_mgr.disconnect_client(client_id);
            }
        }
    });

    let mut builder = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::UPGRADE, "websocket")
        .header(header::CONNECTION, "Upgrade")
        .header(header::SEC_WEBSOCKET_ACCEPT, accept_key);
    if let Some(headers) = builder.headers_mut() {
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
    }
    builder
        .body(Full::new(Bytes::new()))
        .expect("valid 101 Switching Protocols response")
}

async fn drive_websocket_session(
    ws_stream: WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    client_id: u64,
    mut outbound: ClientOutbound,
    ws_auth: WsAuth,
    manager: Arc<ServerManager>,
    mut shutdown_rx: watch::Receiver<bool>,
    http_shutting_down: Arc<AtomicBool>,
) {
    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let (pong_tx, mut pong_rx) = mpsc::channel::<Bytes>(8);

    let auth_kind = ws_auth.client_kind();
    let session_token = ws_auth.session_token();
    let writer_mgr = Arc::clone(&manager);
    let writer_http_shutting_down = Arc::clone(&http_shutting_down);

    let mut writer_task = tokio::spawn(async move {
        let mut pong_closed = false;
        loop {
            tokio::select! {
                biased;
                maybe_pong = pong_rx.recv(), if !pong_closed => {
                    match maybe_pong {
                        Some(payload) => {
                            if ws_tx.send(Message::Pong(payload)).await.is_err() {
                                break;
                            }
                        }
                        None => {
                            pong_closed = true;
                        }
                    }
                }
                maybe_frame = outbound.next_frame() => {
                    match maybe_frame {
                        Some(frame) => {
                            match try_encode_frame(&frame) {
                                Ok(payload) => {
                                    if ws_tx.send(Message::Binary(payload)).await.is_err() {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        client_id,
                                        error = %e,
                                        "failed to encode outbound WS wire frame"
                                    );
                                    break;
                                }
                            }
                        }
                        None => {
                            let close_frame = select_server_close_frame(
                                &outbound,
                                &writer_mgr,
                                session_token.as_deref(),
                                writer_http_shutting_down.load(Ordering::Acquire),
                            );
                            let _ = tokio::time::timeout(
                                WS_CLOSE_FLUSH_TIMEOUT,
                                ws_tx.send(Message::Close(Some(close_frame))),
                            )
                            .await;
                            let _ = tokio::time::timeout(WS_CLOSE_FLUSH_TIMEOUT, ws_tx.close()).await;
                            break;
                        }
                    }
                }
            }
        }
    });

    let mut writer_finished = false;
    loop {
        tokio::select! {
            _ = &mut writer_task => {
                writer_finished = true;
                break;
            }
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                http_shutting_down.store(true, Ordering::Release);
                manager.disconnect_client(client_id);
                break;
            }
            maybe_msg = ws_rx.next() => {
                match maybe_msg {
                    Some(Ok(Message::Binary(data))) => {
                        match decode_frame(&data) {
                            Ok(frame) => {
                                let frame = enforce_ws_client_kind(frame, auth_kind);
                                if let Err(e) = manager.process_client_frame(client_id, frame).await {
                                    tracing::debug!(client_id, error = %e, "error handling WS frame");
                                }
                            }
                            Err(e) => {
                                tracing::debug!(client_id, error = %e, "invalid binary wire frame over WS");
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = pong_tx.try_send(payload);
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None => {
                        break;
                    }
                    Some(Ok(Message::Text(_))) => {
                        tracing::debug!(client_id, "unexpected text frame on binary dorat WS");
                        break;
                    }
                    Some(Ok(Message::Frame(_))) => {}
                    Some(Err(e)) => {
                        tracing::debug!(client_id, error = %e, "WS read error");
                        break;
                    }
                }
            }
        }
    }

    manager.disconnect_client(client_id);
    drop(pong_tx);
    if !writer_finished
        && tokio::time::timeout(WS_WRITER_JOIN_TIMEOUT, &mut writer_task)
            .await
            .is_err()
    {
        writer_task.abort();
    }
}

/// Selects the RFC 6455 close code sent when the server terminates a WebSocket session:
/// - `CloseCode::Away (1001)` for slow-client eviction, server shutdown, or HTTP listener rebind/shutdown
/// - `CloseCode::Policy (1008)` strictly for authentication / session revocation
pub fn select_server_close_frame(
    outbound: &ClientOutbound,
    manager: &ServerManager,
    session_token: Option<&str>,
    http_shutting_down: bool,
) -> CloseFrame {
    if outbound.is_evicted() {
        return CloseFrame {
            code: CloseCode::Away,
            reason: "slow client evicted".into(),
        };
    }
    if manager.is_shutting_down() {
        return CloseFrame {
            code: CloseCode::Away,
            reason: "server shutting down".into(),
        };
    }
    if session_token.is_some_and(|tok| !manager.auth_guard().validate_session(tok)) {
        return CloseFrame {
            code: CloseCode::Policy,
            reason: "session revoked".into(),
        };
    }
    if http_shutting_down {
        return CloseFrame {
            code: CloseCode::Away,
            reason: "remote listener shutting down".into(),
        };
    }
    CloseFrame {
        code: CloseCode::Policy,
        reason: "disconnected by server".into(),
    }
}

/// Prevents cookie-authenticated browser clients from claiming `RemoteDesktop` or
/// `LocalDesktop` in their `Hello` handshake.
fn enforce_ws_client_kind(frame: WireFrame, auth_kind: ClientKind) -> WireFrame {
    if auth_kind != ClientKind::Web {
        return frame;
    }
    if let WireFrame::ControlJson(ref raw) = frame
        && let Ok(ClientControl::Hello {
            protocol_version,
            client_kind,
            vt_build_id,
            supports_snapshot,
            dark,
        }) = serde_json::from_str::<ClientControl>(raw)
        && client_kind != ClientKind::Web
    {
        tracing::warn!(
            requested = ?client_kind,
            "cookie-authenticated WebSocket client attempted to claim non-Web ClientKind; clamping to Web"
        );
        let clamped = ClientControl::Hello {
            protocol_version,
            client_kind: ClientKind::Web,
            vt_build_id,
            supports_snapshot,
            dark,
        };
        if let Ok(rewritten) = WireFrame::client_control(&clamped) {
            return rewritten;
        }
    }
    frame
}

fn handle_static_asset(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Response<Full<Bytes>> {
    if method != Method::GET && method != Method::HEAD {
        return method_not_allowed("GET, HEAD");
    }

    let accept_gzip = accepts_gzip(headers);
    let Some(asset) = serve_web_asset(path, accept_gzip) else {
        let body = if method == Method::HEAD {
            Bytes::new()
        } else {
            Bytes::from_static(b"not found")
        };
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Full::new(body))
            .expect("valid 404 response");
    };

    let content_len = asset.body.len();
    let body = if method == Method::HEAD {
        Bytes::new()
    } else {
        Bytes::from(asset.body)
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, asset.content_type)
        .header(header::CONTENT_LENGTH, content_len.to_string())
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::VARY, "Accept-Encoding");

    if asset.is_gzip {
        builder = builder.header(header::CONTENT_ENCODING, "gzip");
    }

    builder
        .body(Full::new(body))
        .expect("valid static asset response")
}

fn validate_ws_upgrade_headers(headers: &HeaderMap) -> Option<&str> {
    if !has_header_token(headers, &header::CONNECTION, "upgrade") {
        return None;
    }
    if !has_header_token(headers, &header::UPGRADE, "websocket") {
        return None;
    }
    let version = single_header_str(headers, &header::SEC_WEBSOCKET_VERSION).ok()??;
    if version.trim() != "13" {
        return None;
    }
    let key = single_header_str(headers, &header::SEC_WEBSOCKET_KEY).ok()??.trim();
    if key.is_empty() {
        return None;
    }
    Some(key)
}

fn has_header_token(headers: &HeaderMap, name: &HeaderName, expected: &str) -> bool {
    for val in headers.get_all(name) {
        if let Ok(s) = val.to_str() {
            for token in s.split(',') {
                if token.trim().eq_ignore_ascii_case(expected) {
                    return true;
                }
            }
        }
    }
    false
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    for val in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(s) = val.to_str() else {
            continue;
        };
        for item in s.split(',') {
            let mut parts = item.split(';');
            let Some(encoding) = parts.next().map(str::trim) else {
                continue;
            };
            if !encoding.eq_ignore_ascii_case("gzip") {
                continue;
            }
            let mut allowed = true;
            for param in parts {
                if let Some((k, v)) = param.split_once('=')
                    && k.trim().eq_ignore_ascii_case("q")
                {
                    if let Ok(q) = v.trim().parse::<f32>() {
                        allowed = q > 0.0;
                    } else {
                        allowed = false;
                    }
                }
            }
            if allowed {
                return true;
            }
        }
    }
    false
}

fn single_header_str<'a>(
    headers: &'a HeaderMap,
    name: &HeaderName,
) -> Result<Option<&'a str>, ()> {
    let mut iter = headers.get_all(name).iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err(());
    }
    first.to_str().map(Some).map_err(|_| ())
}

fn single_header_str_by_name<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, ()> {
    let mut iter = headers.get_all(name).iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err(());
    }
    first.to_str().map(Some).map_err(|_| ())
}

fn joined_header(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut out = String::new();
    for val in headers.get_all(name) {
        let Ok(s) = val.to_str() else {
            return None;
        };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(trimmed);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn joined_cookie_header(headers: &HeaderMap) -> Option<String> {
    let mut out = String::new();
    for val in headers.get_all(header::COOKIE) {
        let Ok(s) = val.to_str() else {
            continue;
        };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("; ");
        }
        out.push_str(trimmed);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn json_response(status: StatusCode, body: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Full::new(Bytes::from(body)))
        .expect("valid JSON HTTP response")
}

fn json_error_response(status: StatusCode, message: &str) -> Response<Full<Bytes>> {
    let body = serde_json::json!({ "error": message }).to_string();
    json_response(status, body)
}

fn rate_limited_response(retry_after_secs: u64) -> Response<Full<Bytes>> {
    let body = serde_json::json!({
        "error": "too many attempts",
        "retry_after_secs": retry_after_secs,
    })
    .to_string();
    let mut resp = json_response(StatusCode::TOO_MANY_REQUESTS, body);
    if let Ok(val) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

fn method_not_allowed(allow: &'static str) -> Response<Full<Bytes>> {
    let mut resp = json_error_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    resp.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(allow));
    resp
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}
