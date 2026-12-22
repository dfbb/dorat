//! Single-port HTTP/1.1 + WebSocket remote entry for `dorat server`.
//!
//! Supports three explicit request transports:
//! - [`RequestTransport::LocalTcp`]: loopback-only TCP listener strictly bound to `127.0.0.1:<port>`
//!   (no reverse-proxy header trust).
//! - [`RequestTransport::CloudflareTunnel`]: in-process Cloudflare Quick Tunnel QUIC `DataStream`
//!   bridge (`ServerTunnelOrigin`), which always treats traffic as HTTPS terminated at Cloudflare
//!   Edge and strictly enforces `Origin == https://<public_hostname>`.
//! - [`RequestTransport::SshTunnel`]: in-process SSH reverse-forwarded HTTP/1.1 stream
//!   (`ServerTunnelOrigin::serve_http1_stream`), which always treats traffic as HTTPS terminated
//!   at the SSH provider gateway, never trusts forwarded IP headers, and strictly enforces
//!   `Origin == https://<public_hostname>`.

use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use dorat_core::config::RemoteConfig;
use dorat_core::fixed_url::{
    LIVECODES_BASE_URL, LIVECODES_GH_PAGES_SANDBOX_ORIGIN, LIVECODES_SANDBOX_ORIGIN,
};
use dorat_core::protocol::{
    ClientControl, ClientKind, MAX_FRAME_LEN, ProtocolError, WireFrame, decode_wire_packet,
    encode_wire_packet, try_encode_frame,
};
use dorat_core::security::{
    AuthResult, REMOTE_PASSWORD_HEADER, SecurityError, TrustedProxy, canonical_ip,
    extract_session_cookie, format_clear_session_cookie, format_session_cookie,
    validate_password_strength,
};
use dorat_tunnel::{
    QuicBidiStream, TunnelHttpRequest, TunnelHttpResponse, TunnelIoStream, TunnelOrigin,
    TunnelWsDecision, TunnelWsRequest, TunnelWsUpgradeFn,
};
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, Role, WebSocketConfig};

use crate::manager::ServerManager;
use crate::session::{ClientOutbound, RemoteHistoryPacer, approx_frame_bytes};
use crate::web_assets::serve_web_asset;

const MAX_LOGIN_BODY_BYTES: usize = 4096;
const HTTP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const LOGIN_BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);
const WS_CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);
const WS_WRITER_JOIN_TIMEOUT: Duration = Duration::from_secs(1);
const WS_SERVER_PING_INTERVAL: Duration = Duration::from_secs(30);
const WS_SERVER_LIVENESS_TIMEOUT: Duration = Duration::from_secs(90);
const WS_BATCH_MAX_FRAMES: usize = 64;
const WS_BATCH_MAX_BYTES: usize = 192 * 1024;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const IS_DIRECT_TLS: bool = false;
const BOOTSTRAP_HEADER_NAME: &str = "x-dorat-bootstrap";
const WS_SUBPROTOCOL_V1: &str = "dorat.v1";
const WS_SUBPROTOCOL_TOKEN_PREFIX: &str = "dorat.token.";
const CORS_ALLOW_METHODS: &str = "GET, HEAD, POST, OPTIONS";
const CORS_ALLOW_HEADERS: &str = "Content-Type, Authorization, X-Dorat-Bootstrap";
const CORS_MAX_AGE: &str = "86400";

/// Explicit transport provenance for HTTP and WebSocket security policy evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestTransport<'a> {
    /// Local TCP HTTP/1.1 listener (preserves `remote.trusted_proxy` / CIDR policy).
    LocalTcp { peer_ip: IpAddr },
    /// In-process Cloudflare Quick Tunnel QUIC `DataStream` (`https://<public_hostname>`).
    CloudflareTunnel { public_hostname: &'a str },
    /// In-process SSH reverse-forwarded HTTP/1.1 stream (`https://<public_hostname>`).
    SshTunnel { public_hostname: &'a str },
}

#[derive(Debug, Clone)]
enum OwnedRequestTransport {
    LocalTcp { peer_ip: IpAddr },
    SshTunnel { public_hostname: String },
}

impl OwnedRequestTransport {
    fn as_ref(&self) -> RequestTransport<'_> {
        match self {
            Self::LocalTcp { peer_ip } => RequestTransport::LocalTcp { peer_ip: *peer_ip },
            Self::SshTunnel { public_hostname } => RequestTransport::SshTunnel {
                public_hostname: public_hostname.as_str(),
            },
        }
    }
}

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
    origin_header: Option<String>,
    origin_valid: bool,
    bootstrap_origin_valid: bool,
    has_bootstrap_header: bool,
    bearer_token: Option<String>,
    is_https: bool,
    session_cookie: Option<String>,
    /// True for `RequestTransport::CloudflareTunnel` and `RequestTransport::SshTunnel`,
    /// enforcing strict `Origin` validation BEFORE either Cookie or `X-Remote-Password`
    /// authentication.
    require_origin_for_password_ws: bool,
}

/// In-process [`TunnelOrigin`] implementation bridging Cloudflare Quick Tunnel QUIC
/// `DataStream`s and SSH reverse-forwarded HTTP/1.1 streams directly into `dorat-server`'s
/// transport-neutral HTTP/WS handlers.
pub struct ServerTunnelOrigin {
    manager: Arc<ServerManager>,
    shutdown_rx: watch::Receiver<bool>,
    tunnel_shutting_down: Arc<AtomicBool>,
}

impl ServerTunnelOrigin {
    pub fn new(
        manager: Arc<ServerManager>,
        shutdown_rx: watch::Receiver<bool>,
        tunnel_shutting_down: Arc<AtomicBool>,
    ) -> Self {
        Self {
            manager,
            shutdown_rx,
            tunnel_shutting_down,
        }
    }
}

impl TunnelOrigin for ServerTunnelOrigin {
    fn handle_http(
        &self,
        req: TunnelHttpRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelHttpResponse> + Send>> {
        let manager = Arc::clone(&self.manager);
        Box::pin(async move { handle_tunnel_http_request(req, &manager) })
    }

    fn handle_websocket(
        &self,
        req: TunnelWsRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelWsDecision> + Send>> {
        let manager = Arc::clone(&self.manager);
        let shutdown_rx = self.shutdown_rx.clone();
        let tunnel_shutting_down = Arc::clone(&self.tunnel_shutting_down);
        Box::pin(async move {
            handle_tunnel_websocket_request(req, manager, shutdown_rx, tunnel_shutting_down)
        })
    }

    fn serve_http1_stream(
        &self,
        public_hostname: String,
        stream: TunnelIoStream,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let manager = Arc::clone(&self.manager);
        let shutdown_rx = self.shutdown_rx.clone();
        let tunnel_shutting_down = Arc::clone(&self.tunnel_shutting_down);
        Box::pin(async move {
            serve_http1_stream(
                stream,
                OwnedRequestTransport::SshTunnel { public_hostname },
                manager,
                shutdown_rx,
                tunnel_shutting_down,
            )
            .await;
        })
    }
}

/// Ensures a registered remote client is cleaned up if a WebSocket upgrade future is
/// dropped before running (e.g. QUIC `101` preamble write failure or task cancellation).
struct RegisteredClientGuard {
    manager: Arc<ServerManager>,
    client_id: u64,
}

impl Drop for RegisteredClientGuard {
    fn drop(&mut self) {
        self.manager.disconnect_client(self.client_id);
    }
}

/// Validates `RemoteConfig` and starts the single-port HTTP/1.1 + WebSocket server
/// strictly bound to `127.0.0.1:<cfg.port>`.
pub async fn spawn_remote_http(
    cfg: &RemoteConfig,
    manager: Arc<ServerManager>,
) -> Result<RemoteHttpHandle, HttpError> {
    if !cfg.enabled {
        return Err(HttpError::Disabled);
    }

    validate_password_strength(&cfg.password)?;
    let bind_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    // Keep ServerManager's shared AuthGuard synchronized with `cfg` without clearing
    // valid sessions unnecessarily during listener-only rebinds (e.g. port changes).
    let auth = manager.auth_guard();
    auth.update_proxy_policy(TrustedProxy::None, Vec::new());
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
    shutdown_rx: watch::Receiver<bool>,
    http_shutting_down: Arc<AtomicBool>,
) {
    let _ = stream.set_nodelay(true);
    serve_http1_stream(
        stream,
        OwnedRequestTransport::LocalTcp {
            peer_ip: peer_addr.ip(),
        },
        manager,
        shutdown_rx,
        http_shutting_down,
    )
    .await;
}

async fn serve_http1_stream<S>(
    stream: S,
    transport: OwnedRequestTransport,
    manager: Arc<ServerManager>,
    mut shutdown_rx: watch::Receiver<bool>,
    shutting_down: Arc<AtomicBool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let svc_transport = transport.clone();
    let svc_mgr = Arc::clone(&manager);
    let svc_shutdown = shutdown_rx.clone();
    let svc_shutting_down = Arc::clone(&shutting_down);

    let service = service_fn(move |req: Request<Incoming>| {
        let req_transport = svc_transport.clone();
        let mgr = Arc::clone(&svc_mgr);
        let ws_shutdown = svc_shutdown.clone();
        let ws_shutting_down = Arc::clone(&svc_shutting_down);
        async move {
            Ok::<Response<Full<Bytes>>, Infallible>(
                handle_http_request(
                    req,
                    req_transport.as_ref(),
                    mgr,
                    ws_shutdown,
                    ws_shutting_down,
                )
                .await,
            )
        }
    });

    let mut builder = http1::Builder::new();
    builder
        .keep_alive(true)
        .timer(TokioTimer::new())
        .header_read_timeout(HTTP_HEADER_READ_TIMEOUT);
    let conn = builder.serve_connection(io, service).with_upgrades();
    let mut conn = pin!(conn);

    tokio::select! {
        res = conn.as_mut() => {
            if let Err(e) = res {
                tracing::debug!(?transport, error = %e, "remote HTTP connection closed with error");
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
    transport: RequestTransport<'_>,
    manager: Arc<ServerManager>,
    shutdown_rx: watch::Receiver<bool>,
    http_shutting_down: Arc<AtomicBool>,
) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let sec = extract_security_context(req.headers(), transport, &manager);

    let resp = match path.as_str() {
        "/_remote/status" => {
            if method == Method::OPTIONS && sec.bootstrap_origin_valid {
                handle_cors_preflight(&sec)
            } else {
                let mut r = handle_remote_status(&method, &sec, &manager);
                apply_bootstrap_cors_headers(&mut r, &sec);
                r
            }
        }
        "/_remote/login" => {
            if method == Method::OPTIONS && sec.bootstrap_origin_valid {
                handle_cors_preflight(&sec)
            } else {
                let mut r = handle_tcp_remote_login(req, &method, &sec, &manager).await;
                apply_bootstrap_cors_headers(&mut r, &sec);
                r
            }
        }
        "/_remote/logout" => {
            if method == Method::OPTIONS && sec.bootstrap_origin_valid {
                handle_cors_preflight(&sec)
            } else {
                let mut r = handle_remote_logout(&method, &sec, &manager);
                apply_bootstrap_cors_headers(&mut r, &sec);
                r
            }
        }
        "/ws" => {
            return into_hyper_response(handle_ws_upgrade(
                req,
                &method,
                &sec,
                manager,
                shutdown_rx,
                http_shutting_down,
            ));
        }
        p if p.starts_with("/_remote/") => {
            if method == Method::OPTIONS && sec.bootstrap_origin_valid {
                handle_cors_preflight(&sec)
            } else {
                let mut r = json_error_response(StatusCode::NOT_FOUND, "unknown remote endpoint");
                apply_bootstrap_cors_headers(&mut r, &sec);
                r
            }
        }
        _ => {
            if method == Method::OPTIONS && sec.bootstrap_origin_valid && is_static_web_asset_path(&path) {
                handle_cors_preflight(&sec)
            } else {
                let mut r = handle_static_asset(&method, &path, req.headers());
                if is_static_web_asset_path(&path) {
                    apply_bootstrap_cors_headers(&mut r, &sec);
                }
                r
            }
        }
    };
    into_hyper_response(resp)
}

fn handle_tunnel_http_request(
    req: TunnelHttpRequest,
    manager: &ServerManager,
) -> TunnelHttpResponse {
    let path = req.uri.path().to_string();
    let sec = extract_security_context(
        &req.headers,
        RequestTransport::CloudflareTunnel {
            public_hostname: &req.public_hostname,
        },
        manager,
    );

    match path.as_str() {
        "/_remote/status" => {
            if req.method == Method::OPTIONS && sec.bootstrap_origin_valid {
                handle_cors_preflight(&sec)
            } else {
                let mut r = handle_remote_status(&req.method, &sec, manager);
                apply_bootstrap_cors_headers(&mut r, &sec);
                r
            }
        }
        "/_remote/login" => {
            if req.method == Method::OPTIONS && sec.bootstrap_origin_valid {
                handle_cors_preflight(&sec)
            } else {
                let mut r = handle_tunnel_remote_login(&req.method, req.body, &sec, manager);
                apply_bootstrap_cors_headers(&mut r, &sec);
                r
            }
        }
        "/_remote/logout" => {
            if req.method == Method::OPTIONS && sec.bootstrap_origin_valid {
                handle_cors_preflight(&sec)
            } else {
                let mut r = handle_remote_logout(&req.method, &sec, manager);
                apply_bootstrap_cors_headers(&mut r, &sec);
                r
            }
        }
        "/ws" => {
            if req.method != Method::GET {
                return method_not_allowed("GET");
            }
            if let Err(resp) = authenticate_ws_request(&req.headers, &sec, manager) {
                return resp;
            }
            json_error_response(StatusCode::BAD_REQUEST, "invalid websocket upgrade request")
        }
        p if p.starts_with("/_remote/") => {
            if req.method == Method::OPTIONS && sec.bootstrap_origin_valid {
                handle_cors_preflight(&sec)
            } else {
                let mut r = json_error_response(StatusCode::NOT_FOUND, "unknown remote endpoint");
                apply_bootstrap_cors_headers(&mut r, &sec);
                r
            }
        }
        _ => {
            if req.method == Method::OPTIONS
                && sec.bootstrap_origin_valid
                && is_static_web_asset_path(&path)
            {
                handle_cors_preflight(&sec)
            } else {
                let mut r = handle_static_asset(&req.method, &path, &req.headers);
                if is_static_web_asset_path(&path) {
                    apply_bootstrap_cors_headers(&mut r, &sec);
                }
                r
            }
        }
    }
}

fn handle_tunnel_websocket_request(
    req: TunnelWsRequest,
    manager: Arc<ServerManager>,
    shutdown_rx: watch::Receiver<bool>,
    tunnel_shutting_down: Arc<AtomicBool>,
) -> TunnelWsDecision {
    if req.uri.path() != "/ws" {
        return TunnelWsDecision::Reject(json_error_response(
            StatusCode::NOT_FOUND,
            "unknown websocket endpoint",
        ));
    }
    if req.method != Method::GET {
        return TunnelWsDecision::Reject(method_not_allowed("GET"));
    }

    let sec = extract_security_context(
        &req.headers,
        RequestTransport::CloudflareTunnel {
            public_hostname: &req.public_hostname,
        },
        &manager,
    );

    let (ws_auth, selected_subprotocol) = match authenticate_ws_request(&req.headers, &sec, &manager) {
        Ok(auth) => auth,
        Err(resp) => return TunnelWsDecision::Reject(resp),
    };

    // Cloudflare Edge strips hop-by-hop `Connection` and `Upgrade` headers on
    // `ConnectionType::Websocket` streams, while preserving `Sec-WebSocket-Version` & `Key`.
    let ws_key = match validate_ws_upgrade_headers(&req.headers, false) {
        Some(key) => key.to_string(),
        None => {
            return TunnelWsDecision::Reject(json_error_response(
                StatusCode::BAD_REQUEST,
                "invalid websocket upgrade request",
            ));
        }
    };
    let accept_key = derive_accept_key(ws_key.as_bytes());

    // Register remote client BEFORE returning 101 so concurrent logout/password rotation
    // cannot miss this connection between handshake and stream handoff.
    let session_token = ws_auth.session_token();
    let (client_id, outbound) = manager.register_client(false, session_token.clone());

    if let Some(ref tok) = session_token
        && !manager.auth_guard().validate_session(tok)
    {
        manager.disconnect_client(client_id);
        return TunnelWsDecision::Reject(json_error_response(
            StatusCode::UNAUTHORIZED,
            "session revoked",
        ));
    }

    let response = build_ws_switching_protocols_response(&accept_key, selected_subprotocol);
    let guard = RegisteredClientGuard {
        manager: Arc::clone(&manager),
        client_id,
    };
    let upgrade_mgr = Arc::clone(&manager);
    let on_upgraded: TunnelWsUpgradeFn = Box::new(move |stream: QuicBidiStream| {
        Box::pin(async move {
            let _guard = guard;
            let mut ws_cfg = WebSocketConfig::default();
            ws_cfg.max_message_size = Some(MAX_FRAME_LEN);
            ws_cfg.max_frame_size = Some(MAX_FRAME_LEN);

            let ws_stream =
                WebSocketStream::from_raw_socket(stream, Role::Server, Some(ws_cfg)).await;
            drive_websocket_session(
                ws_stream,
                client_id,
                outbound,
                ws_auth,
                upgrade_mgr,
                shutdown_rx,
                tunnel_shutting_down,
            )
            .await;
        })
    });

    TunnelWsDecision::Accept {
        response,
        on_upgraded,
    }
}

fn extract_security_context(
    headers: &HeaderMap,
    transport: RequestTransport<'_>,
    manager: &ServerManager,
) -> RequestSecurityContext {
    let session_cookie = joined_cookie_header(headers).and_then(|c| extract_session_cookie(&c));
    let origin_header = single_header_str(headers, &header::ORIGIN)
        .ok()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let bootstrap_origin_valid = is_allowed_bootstrap_origin(origin_header.as_deref());
    let has_bootstrap_header = single_header_str_by_name(headers, BOOTSTRAP_HEADER_NAME)
        .ok()
        .flatten()
        .is_some_and(|v| v.trim() == "1");
    let bearer_token = extract_bearer_token(headers);

    match transport {
        RequestTransport::LocalTcp { peer_ip } => {
            let auth = manager.auth_guard();

            let cf_connecting_ip = single_header_str_by_name(headers, "cf-connecting-ip")
                .ok()
                .flatten();
            let x_forwarded_for = joined_header(headers, "x-forwarded-for");
            let x_forwarded_host = joined_header(headers, "x-forwarded-host");
            let x_forwarded_proto = joined_header(headers, "x-forwarded-proto");

            let client_ip =
                auth.extract_client_ip(peer_ip, cf_connecting_ip, x_forwarded_for.as_deref());
            let is_https =
                auth.is_https_request(IS_DIRECT_TLS, peer_ip, x_forwarded_proto.as_deref());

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

            RequestSecurityContext {
                peer_ip,
                client_ip,
                origin_header,
                origin_valid,
                bootstrap_origin_valid,
                has_bootstrap_header,
                bearer_token,
                is_https,
                session_cookie,
                require_origin_for_password_ws: false,
            }
        }
        RequestTransport::CloudflareTunnel { public_hostname } => {
            let sentinel_ip = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
            let client_ip = single_header_str_by_name(headers, "cf-connecting-ip")
                .ok()
                .flatten()
                .and_then(parse_cf_connecting_ip)
                .unwrap_or(sentinel_ip);

            let origin_valid = match single_header_str(headers, &header::ORIGIN) {
                Ok(origin) => validate_tunnel_origin(origin, public_hostname),
                Err(()) => false,
            };

            RequestSecurityContext {
                peer_ip: sentinel_ip,
                client_ip,
                origin_header,
                origin_valid,
                bootstrap_origin_valid,
                has_bootstrap_header,
                bearer_token,
                is_https: true,
                session_cookie,
                require_origin_for_password_ws: true,
            }
        }
        RequestTransport::SshTunnel { public_hostname } => {
            let sentinel_ip = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
            let origin_valid = match single_header_str(headers, &header::ORIGIN) {
                Ok(origin) => validate_tunnel_origin(origin, public_hostname),
                Err(()) => false,
            };

            RequestSecurityContext {
                peer_ip: sentinel_ip,
                client_ip: sentinel_ip,
                origin_header,
                origin_valid,
                bootstrap_origin_valid,
                has_bootstrap_header,
                bearer_token,
                is_https: true,
                session_cookie,
                require_origin_for_password_ws: true,
            }
        }
    }
}

/// Validates whether an HTTP `Origin` header matches an allowed LiveCodes bootstrap sandbox.
///
/// Strictly permits only HTTPS port 443 origins without userinfo/path/query/fragment:
/// - `https://livecodes-sandbox.pages.dev` (`LIVECODES_SANDBOX_ORIGIN`)
/// - `https://live-codes.github.io` (`LIVECODES_GH_PAGES_SANDBOX_ORIGIN`)
/// - `https://livecodes.io` (`LIVECODES_BASE_URL`)
/// - `https://<single-dns-label>.livecodes-sandbox.pages.dev`
pub fn is_allowed_bootstrap_origin(origin: Option<&str>) -> bool {
    let Some(raw) = origin else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some((scheme, authority)) = trimmed.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }
    if authority.bytes().filter(|&b| b == b':').count() > 1 {
        return false;
    }
    let (host, port) = if let Some((h, p_str)) = authority.split_once(':') {
        let Ok(p) = p_str.parse::<u16>() else {
            return false;
        };
        if p == 0 {
            return false;
        }
        (h, p)
    } else {
        (authority, 443u16)
    };
    if port != 443 || host.is_empty() {
        return false;
    }

    let lower = host.to_ascii_lowercase();
    let sandbox_host = LIVECODES_SANDBOX_ORIGIN
        .strip_prefix("https://")
        .unwrap_or("livecodes-sandbox.pages.dev");
    let gh_pages_host = LIVECODES_GH_PAGES_SANDBOX_ORIGIN
        .strip_prefix("https://")
        .unwrap_or("live-codes.github.io");
    let base_host = LIVECODES_BASE_URL
        .strip_prefix("https://")
        .unwrap_or("livecodes.io");

    if lower == sandbox_host || lower == gh_pages_host || lower == base_host {
        return true;
    }

    let suffix = format!(".{sandbox_host}");
    if let Some(sublabel) = lower.strip_suffix(&suffix) {
        return is_valid_single_dns_label(sublabel);
    }

    false
}

fn is_valid_single_dns_label(label: &str) -> bool {
    if label.is_empty() || label.len() > 63 {
        return false;
    }
    let bytes = label.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

fn is_static_web_asset_path(path: &str) -> bool {
    matches!(path, "/" | "/index.html" | "/style.css")
        || path.starts_with("/js/")
        || path.starts_with("/vendor/")
        || path.ends_with(".svg")
}

fn handle_cors_preflight(sec: &RequestSecurityContext) -> TunnelHttpResponse {
    let mut headers = HeaderMap::new();
    if let Some(ref origin) = sec.origin_header
        && let Ok(val) = HeaderValue::from_str(origin)
    {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(CORS_ALLOW_METHODS),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(CORS_ALLOW_HEADERS),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static(CORS_MAX_AGE),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    TunnelHttpResponse::new(StatusCode::NO_CONTENT, headers, Bytes::new())
}

fn apply_bootstrap_cors_headers(resp: &mut TunnelHttpResponse, sec: &RequestSecurityContext) {
    if !sec.bootstrap_origin_valid {
        return;
    }
    if let Some(ref origin) = sec.origin_header
        && let Ok(val) = HeaderValue::from_str(origin)
    {
        resp.headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
        append_vary_origin(&mut resp.headers);
    }
    // Zero-CSRF invariant: never emit Access-Control-Allow-Credentials.
    resp.headers.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
}

fn append_vary_origin(headers: &mut HeaderMap) {
    if let Some(existing) = headers.get(header::VARY).and_then(|v| v.to_str().ok()) {
        if existing
            .split(',')
            .any(|tok| tok.trim().eq_ignore_ascii_case("origin"))
        {
            return;
        }
        let merged = format!("{existing}, Origin");
        if let Ok(val) = HeaderValue::from_str(&merged) {
            headers.insert(header::VARY, val);
        }
    } else {
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = single_header_str(headers, &header::AUTHORIZATION).ok()??;
    let trimmed = raw.trim();
    let (scheme, token) = trimmed.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty()
        || token
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    Some(token.to_string())
}

#[derive(Debug, Default, PartialEq, Eq)]
struct WsSubprotocols {
    has_dorat_v1: bool,
    token: Option<String>,
    duplicate_token: bool,
}

fn parse_ws_subprotocols(headers: &HeaderMap) -> WsSubprotocols {
    let mut out = WsSubprotocols::default();
    for val in headers.get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        let Ok(s) = val.to_str() else {
            continue;
        };
        for raw_item in s.split(',') {
            let item = raw_item.trim();
            if item.is_empty() {
                continue;
            }
            if item == WS_SUBPROTOCOL_V1 {
                out.has_dorat_v1 = true;
            } else if let Some(tok) = item.strip_prefix(WS_SUBPROTOCOL_TOKEN_PREFIX) {
                if tok.is_empty()
                    || tok
                        .bytes()
                        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
                {
                    out.duplicate_token = true;
                } else if out.token.is_some() {
                    out.duplicate_token = true;
                } else {
                    out.token = Some(tok.to_string());
                }
            }
        }
    }
    out
}

fn parse_cf_connecting_ip(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return Some(canonical_ip(ip));
    }
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Some(canonical_ip(sock.ip()));
    }
    None
}

fn validate_tunnel_origin(origin: Option<&str>, public_hostname: &str) -> bool {
    let expected_host = public_hostname.trim();
    if expected_host.is_empty()
        || expected_host.contains('/')
        || expected_host.contains('@')
        || expected_host.contains('?')
        || expected_host.contains('#')
        || expected_host.contains(':')
        || expected_host
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }

    let Some(origin_raw) = origin else {
        return false;
    };
    let trimmed = origin_raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some((scheme_raw, authority)) = trimmed.split_once("://") else {
        return false;
    };
    if !scheme_raw.eq_ignore_ascii_case("https") {
        return false;
    }

    let s = authority.trim();
    if s.is_empty()
        || s.contains('@')
        || s.contains('/')
        || s.contains('?')
        || s.contains('#')
        || s.bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return false;
    }

    let (origin_host, origin_port) = if let Some(rest) = s.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return false;
        };
        let ipv6_str = &rest[..close];
        let Ok(ipv6) = ipv6_str.parse::<Ipv6Addr>() else {
            return false;
        };
        let after = &rest[close + 1..];
        let port = if after.is_empty() {
            443u16
        } else {
            let Some(port_str) = after.strip_prefix(':') else {
                return false;
            };
            let Ok(p) = port_str.parse::<u16>() else {
                return false;
            };
            if p == 0 {
                return false;
            }
            p
        };
        (format!("[{ipv6}]"), port)
    } else {
        if s.bytes().filter(|&b| b == b':').count() > 1 {
            return false;
        }
        let (host, port) = if let Some((h, p_str)) = s.split_once(':') {
            let Ok(p) = p_str.parse::<u16>() else {
                return false;
            };
            if p == 0 {
                return false;
            }
            (h, p)
        } else {
            (s, 443u16)
        };
        if host.is_empty() {
            return false;
        }
        (host.to_string(), port)
    };

    origin_port == 443 && origin_host.eq_ignore_ascii_case(expected_host)
}

fn handle_remote_status(
    method: &Method,
    sec: &RequestSecurityContext,
    manager: &ServerManager,
) -> TunnelHttpResponse {
    if method != Method::GET {
        return method_not_allowed("GET");
    }
    let auth = manager.auth_guard();
    let authenticated = if sec.bootstrap_origin_valid {
        // Zero-CSRF: cross-origin bootstrap never authenticates via cookies.
        sec.bearer_token
            .as_deref()
            .is_some_and(|tok| auth.validate_session(tok))
    } else if sec.origin_header.is_some() && !sec.origin_valid {
        false
    } else {
        sec.session_cookie
            .as_deref()
            .is_some_and(|tok| auth.validate_session(tok))
            || sec
                .bearer_token
                .as_deref()
                .is_some_and(|tok| auth.validate_session(tok))
    };
    let theme = manager.current_web_theme();
    let body = serde_json::json!({
        "authenticated": authenticated,
        "theme": theme,
    })
    .to_string();
    json_response(StatusCode::OK, body)
}

async fn handle_tcp_remote_login(
    req: Request<Incoming>,
    method: &Method,
    sec: &RequestSecurityContext,
    manager: &ServerManager,
) -> TunnelHttpResponse {
    if method != Method::POST {
        return method_not_allowed("POST");
    }
    if !(sec.origin_valid || (sec.bootstrap_origin_valid && sec.has_bootstrap_header)) {
        tracing::debug!(peer_ip = %sec.peer_ip, "rejected /_remote/login due to invalid or missing Origin");
        return json_error_response(StatusCode::FORBIDDEN, "forbidden origin");
    }

    let collected = match tokio::time::timeout(
        LOGIN_BODY_READ_TIMEOUT,
        Limited::new(req.into_body(), MAX_LOGIN_BODY_BYTES).collect(),
    )
    .await
    {
        Ok(Ok(c)) => c.to_bytes(),
        Ok(Err(_)) => {
            return json_error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "login request body too large",
            );
        }
        Err(_) => {
            return json_error_response(
                StatusCode::REQUEST_TIMEOUT,
                "login request body timed out",
            );
        }
    };

    finish_remote_login(&collected, sec, manager)
}

fn handle_tunnel_remote_login(
    method: &Method,
    body: Bytes,
    sec: &RequestSecurityContext,
    manager: &ServerManager,
) -> TunnelHttpResponse {
    if method != Method::POST {
        return method_not_allowed("POST");
    }
    if !(sec.origin_valid || (sec.bootstrap_origin_valid && sec.has_bootstrap_header)) {
        tracing::debug!(client_ip = %sec.client_ip, "rejected tunnel /_remote/login due to invalid or missing Origin");
        return json_error_response(StatusCode::FORBIDDEN, "forbidden origin");
    }
    if body.len() > MAX_LOGIN_BODY_BYTES {
        return json_error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "login request body too large",
        );
    }

    finish_remote_login(&body, sec, manager)
}

fn finish_remote_login(
    body: &[u8],
    sec: &RequestSecurityContext,
    manager: &ServerManager,
) -> TunnelHttpResponse {
    let payload: LoginRequest = match serde_json::from_slice(body) {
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
            let body = if sec.has_bootstrap_header {
                serde_json::json!({
                    "ok": true,
                    "session_token": token,
                })
                .to_string()
            } else {
                r#"{"ok":true}"#.to_string()
            };
            let mut resp = json_response(StatusCode::OK, body);
            if sec.origin_valid {
                let cookie = format_session_cookie(&token, sec.is_https);
                if let Ok(val) = HeaderValue::from_str(&cookie) {
                    resp.headers.insert(header::SET_COOKIE, val);
                }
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
) -> TunnelHttpResponse {
    if method != Method::POST {
        return method_not_allowed("POST");
    }
    if !(sec.origin_valid || sec.bootstrap_origin_valid) {
        tracing::debug!(peer_ip = %sec.peer_ip, "rejected /_remote/logout due to invalid or missing Origin");
        return json_error_response(StatusCode::FORBIDDEN, "forbidden origin");
    }

    if sec.origin_valid
        && let Some(ref token) = sec.session_cookie
    {
        manager.auth_guard().revoke_session(token);
        let kicked = manager.kick_remote_clients(Some(token));
        tracing::debug!(kicked, "logged out remote cookie session and disconnected active WebSockets");
    }
    if let Some(ref token) = sec.bearer_token {
        manager.auth_guard().revoke_session(token);
        let kicked = manager.kick_remote_clients(Some(token));
        tracing::debug!(kicked, "logged out remote bearer session and disconnected active WebSockets");
    }

    let mut resp = json_response(StatusCode::OK, r#"{"ok":true}"#.to_string());
    if sec.origin_valid {
        let clear_cookie = format_clear_session_cookie(sec.is_https);
        if let Ok(val) = HeaderValue::from_str(&clear_cookie) {
            resp.headers.insert(header::SET_COOKIE, val);
        }
    }
    resp
}

fn authenticate_ws_request(
    headers: &HeaderMap,
    sec: &RequestSecurityContext,
    manager: &ServerManager,
) -> Result<(WsAuth, Option<&'static str>), TunnelHttpResponse> {
    let subprotocols = parse_ws_subprotocols(headers);

    // 1. If X-Remote-Password header is present -> strict Origin check on tunnels,
    //    verify password with rate limiting, and NEVER fall back to Cookie or subprotocol!
    if headers.contains_key(REMOTE_PASSWORD_HEADER) {
        if sec.require_origin_for_password_ws && !sec.origin_valid {
            tracing::debug!(
                client_ip = %sec.client_ip,
                "rejected tunnel /ws due to invalid or missing Origin"
            );
            return Err(json_error_response(StatusCode::FORBIDDEN, "forbidden origin"));
        }
        let candidate = match single_header_str_by_name(headers, REMOTE_PASSWORD_HEADER) {
            Ok(Some(pw)) => pw,
            // Duplicate or non-UTF-8 password headers must still fail auth + count against rate limits.
            _ => "",
        };
        match manager.auth_guard().verify_password(sec.client_ip, candidate) {
            AuthResult::Allowed => Ok((WsAuth::RemoteDesktop, None)),
            AuthResult::InvalidPassword => {
                tracing::debug!(
                    client_ip = %sec.client_ip,
                    "rejected /ws X-Remote-Password: invalid password"
                );
                Err(json_error_response(
                    StatusCode::UNAUTHORIZED,
                    "invalid password",
                ))
            }
            AuthResult::RateLimited { retry_after_secs } => {
                tracing::warn!(
                    client_ip = %sec.client_ip,
                    retry_after_secs,
                    "rate-limited /ws X-Remote-Password attempt"
                );
                Err(rate_limited_response(retry_after_secs))
            }
        }
    } else if subprotocols.duplicate_token || subprotocols.token.is_some() {
        // 2. Subprotocol token auth (`dorat.token.<session_token>`) allowed for both
        //    same-origin and verified LiveCodes bootstrap origins; NEVER falls back to Cookie!
        if !(sec.origin_valid || sec.bootstrap_origin_valid) {
            tracing::debug!(
                peer_ip = %sec.peer_ip,
                "rejected subprotocol /ws due to invalid or missing Origin"
            );
            return Err(json_error_response(StatusCode::FORBIDDEN, "forbidden origin"));
        }
        if subprotocols.duplicate_token {
            return Err(json_error_response(
                StatusCode::BAD_REQUEST,
                "invalid websocket subprotocol token",
            ));
        }
        let Some(token) = subprotocols.token else {
            return Err(json_error_response(
                StatusCode::UNAUTHORIZED,
                "missing session token",
            ));
        };
        if !manager.auth_guard().validate_session(&token) {
            return Err(json_error_response(
                StatusCode::UNAUTHORIZED,
                "invalid or expired session",
            ));
        }
        let selected = subprotocols.has_dorat_v1.then_some(WS_SUBPROTOCOL_V1);
        Ok((WsAuth::Web { session_token: token }, selected))
    } else {
        // 3. Cookie auth strictly requires exact same-origin validation (never bootstrap origins).
        if !sec.origin_valid {
            tracing::debug!(peer_ip = %sec.peer_ip, "rejected cookie /ws due to invalid or missing Origin");
            return Err(json_error_response(StatusCode::FORBIDDEN, "forbidden origin"));
        }
        let Some(token) = sec.session_cookie.as_ref() else {
            return Err(json_error_response(
                StatusCode::UNAUTHORIZED,
                "missing session cookie",
            ));
        };
        if !manager.auth_guard().validate_session(token) {
            return Err(json_error_response(
                StatusCode::UNAUTHORIZED,
                "invalid or expired session",
            ));
        }
        let selected = subprotocols.has_dorat_v1.then_some(WS_SUBPROTOCOL_V1);
        Ok((
            WsAuth::Web {
                session_token: token.clone(),
            },
            selected,
        ))
    }
}

fn handle_ws_upgrade(
    req: Request<Incoming>,
    method: &Method,
    sec: &RequestSecurityContext,
    manager: Arc<ServerManager>,
    shutdown_rx: watch::Receiver<bool>,
    http_shutting_down: Arc<AtomicBool>,
) -> TunnelHttpResponse {
    if method != Method::GET {
        return method_not_allowed("GET");
    }

    let (ws_auth, selected_subprotocol) =
        match authenticate_ws_request(req.headers(), sec, &manager) {
            Ok(auth) => auth,
            Err(resp) => return resp,
        };

    // Validate RFC 6455 upgrade headers (requiring hop-by-hop Connection/Upgrade on LocalTcp).
    let ws_key = match validate_ws_upgrade_headers(req.headers(), true) {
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
        let _guard = RegisteredClientGuard {
            manager: Arc::clone(&upgrade_mgr),
            client_id,
        };
        match hyper::upgrade::on(req).await {
            Ok(upgraded) => {
                let mut ws_cfg = WebSocketConfig::default();
                ws_cfg.max_message_size = Some(MAX_FRAME_LEN);
                ws_cfg.max_frame_size = Some(MAX_FRAME_LEN);

                let ws_stream = WebSocketStream::from_raw_socket(
                    TokioIo::new(upgraded),
                    Role::Server,
                    Some(ws_cfg),
                )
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
            }
        }
    });

    build_ws_switching_protocols_response(&accept_key, selected_subprotocol)
}

fn build_ws_switching_protocols_response(
    accept_key: &str,
    selected_subprotocol: Option<&str>,
) -> TunnelHttpResponse {
    let mut headers = HeaderMap::new();
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    if let Ok(val) = HeaderValue::from_str(accept_key) {
        headers.insert(header::SEC_WEBSOCKET_ACCEPT, val);
    }
    if let Some(proto) = selected_subprotocol
        && let Ok(val) = HeaderValue::from_str(proto)
    {
        headers.insert(header::SEC_WEBSOCKET_PROTOCOL, val);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    TunnelHttpResponse::new(StatusCode::SWITCHING_PROTOCOLS, headers, Bytes::new())
}

enum WsCtrlMsg {
    Ping,
    Pong(Bytes),
}

async fn drive_websocket_session<S>(
    ws_stream: WebSocketStream<S>,
    client_id: u64,
    outbound: ClientOutbound,
    ws_auth: WsAuth,
    manager: Arc<ServerManager>,
    shutdown_rx: watch::Receiver<bool>,
    http_shutting_down: Arc<AtomicBool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    drive_websocket_session_with_timeouts(
        ws_stream,
        client_id,
        outbound,
        ws_auth,
        manager,
        shutdown_rx,
        http_shutting_down,
        WS_SERVER_PING_INTERVAL,
        WS_SERVER_LIVENESS_TIMEOUT,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn drive_websocket_session_with_timeouts<S>(
    ws_stream: WebSocketStream<S>,
    client_id: u64,
    outbound: ClientOutbound,
    ws_auth: WsAuth,
    manager: Arc<ServerManager>,
    mut shutdown_rx: watch::Receiver<bool>,
    http_shutting_down: Arc<AtomicBool>,
    ping_interval: Duration,
    liveness_timeout: Duration,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<WsCtrlMsg>(8);
    let idle_timed_out = Arc::new(AtomicBool::new(false));

    let auth_kind = ws_auth.client_kind();
    let session_token = ws_auth.session_token();
    let writer_mgr = Arc::clone(&manager);
    let writer_http_shutting_down = Arc::clone(&http_shutting_down);
    let writer_idle_timed_out = Arc::clone(&idle_timed_out);

    let mut writer_task = tokio::spawn(async move {
        let mut ctrl_closed = false;
        let mut history_pacer = RemoteHistoryPacer::new();
        let mut batch: Vec<WireFrame> = Vec::with_capacity(WS_BATCH_MAX_FRAMES);
        loop {
            tokio::select! {
                biased;
                maybe_ctrl = ctrl_rx.recv(), if !ctrl_closed => {
                    match maybe_ctrl {
                        Some(WsCtrlMsg::Ping) => {
                            if ws_tx.send(Message::Ping(Bytes::new())).await.is_err() {
                                break;
                            }
                        }
                        Some(WsCtrlMsg::Pong(payload)) => {
                            if ws_tx.send(Message::Pong(payload)).await.is_err() {
                                break;
                            }
                        }
                        None => {
                            ctrl_closed = true;
                        }
                    }
                }
                maybe_frame = outbound.next_frame_with_history_gate(true, &mut history_pacer) => {
                    match maybe_frame {
                        Some(first) => {
                            batch.clear();
                            let mut batch_bytes = approx_frame_bytes(&first);
                            batch.push(first);
                            while batch.len() < WS_BATCH_MAX_FRAMES
                                && batch_bytes < WS_BATCH_MAX_BYTES
                            {
                                let Some(next) = outbound
                                    .try_next_frame_with_history_gate(true, &mut history_pacer)
                                else {
                                    break;
                                };
                                batch_bytes = batch_bytes.saturating_add(approx_frame_bytes(&next));
                                batch.push(next);
                            }

                            if writer_mgr.client_supports_compression(client_id) {
                                match encode_wire_packet(&batch, true) {
                                    Ok(payload) => {
                                        if ws_tx.send(Message::Binary(payload)).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(ProtocolError::FrameTooLarge { .. }) if batch.len() > 1 => {
                                        let mut send_ok = true;
                                        for frame in &batch {
                                            match encode_wire_packet(
                                                std::slice::from_ref(frame),
                                                true,
                                            ) {
                                                Ok(payload) => {
                                                    if ws_tx
                                                        .feed(Message::Binary(payload))
                                                        .await
                                                        .is_err()
                                                    {
                                                        send_ok = false;
                                                        break;
                                                    }
                                                }
                                                Err(e) => {
                                                    tracing::warn!(
                                                        client_id,
                                                        error = %e,
                                                        "failed to encode outbound WS wire frame"
                                                    );
                                                    send_ok = false;
                                                    break;
                                                }
                                            }
                                        }
                                        if !send_ok || ws_tx.flush().await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            client_id,
                                            error = %e,
                                            "failed to encode outbound WS wire packet"
                                        );
                                        break;
                                    }
                                }
                            } else {
                                let mut send_ok = true;
                                for frame in &batch {
                                    match try_encode_frame(frame) {
                                        Ok(payload) => {
                                            if ws_tx.feed(Message::Binary(payload)).await.is_err() {
                                                send_ok = false;
                                                break;
                                            }
                                        }
                                        Err(e) => {
                                            tracing::warn!(
                                                client_id,
                                                error = %e,
                                                "failed to encode outbound WS wire frame"
                                            );
                                            send_ok = false;
                                            break;
                                        }
                                    }
                                }
                                if !send_ok || ws_tx.flush().await.is_err() {
                                    break;
                                }
                            }
                        }
                        None => {
                            let close_frame = if writer_idle_timed_out.load(Ordering::Acquire)
                                && !session_token
                                    .as_deref()
                                    .is_some_and(|tok| !writer_mgr.auth_guard().validate_session(tok))
                            {
                                CloseFrame {
                                    code: CloseCode::Away,
                                    reason: "inbound liveness timeout".into(),
                                }
                            } else {
                                select_server_close_frame(
                                    &outbound,
                                    &writer_mgr,
                                    session_token.as_deref(),
                                    writer_http_shutting_down.load(Ordering::Acquire),
                                )
                            };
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

    let now = tokio::time::Instant::now();
    let mut ping_ticker = tokio::time::interval_at(now + ping_interval, ping_interval);
    ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = now;
    let liveness_sleep = tokio::time::sleep_until(last_rx + liveness_timeout);
    tokio::pin!(liveness_sleep);

    let mut writer_finished = false;
    let mut peer_closed = false;
    loop {
        tokio::select! {
            _ = &mut writer_task => {
                writer_finished = true;
                break;
            }
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                http_shutting_down.store(true, Ordering::Release);
                manager.close_client_outbound(client_id);
                break;
            }
            _ = ping_ticker.tick() => {
                let _ = ctrl_tx.try_send(WsCtrlMsg::Ping);
            }
            _ = &mut liveness_sleep => {
                tracing::debug!(
                    client_id,
                    idle_ms = last_rx.elapsed().as_millis(),
                    "WS peer exceeded inbound liveness timeout; closing session"
                );
                idle_timed_out.store(true, Ordering::Release);
                break;
            }
            maybe_msg = ws_rx.next() => {
                match maybe_msg {
                    Some(Ok(Message::Binary(data))) => {
                        last_rx = tokio::time::Instant::now();
                        liveness_sleep.as_mut().reset(last_rx + liveness_timeout);
                        match decode_wire_packet(&data) {
                            Ok(frames) => {
                                for frame in frames {
                                    let frame = enforce_ws_client_kind(frame, auth_kind);
                                    if let Err(e) = manager.process_client_frame(client_id, frame).await {
                                        tracing::debug!(client_id, error = %e, "error handling WS frame");
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::debug!(client_id, error = %e, "invalid binary wire packet over WS");
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_rx = tokio::time::Instant::now();
                        liveness_sleep.as_mut().reset(last_rx + liveness_timeout);
                        let _ = ctrl_tx.try_send(WsCtrlMsg::Pong(payload));
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_rx = tokio::time::Instant::now();
                        liveness_sleep.as_mut().reset(last_rx + liveness_timeout);
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        peer_closed = true;
                        break;
                    }
                    Some(Ok(Message::Text(_))) => {
                        tracing::debug!(client_id, "unexpected text frame on binary dorat WS");
                        break;
                    }
                    Some(Ok(Message::Frame(_))) => {}
                    Some(Err(e)) => {
                        peer_closed = true;
                        tracing::debug!(client_id, error = %e, "WS read error");
                        break;
                    }
                }
            }
        }
    }

    manager.close_client_outbound(client_id);
    drop(ctrl_tx);
    if !writer_finished
        && tokio::time::timeout(WS_WRITER_JOIN_TIMEOUT, &mut writer_task)
            .await
            .is_err()
    {
        writer_task.abort();
    }
    manager.disconnect_client(client_id);
    if !peer_closed {
        // Briefly drain the peer's RFC 6455 Close reply so Windows Winsock does not emit
        // a TCP RST while unread client bytes or the server's Close(1008/1001) are in flight.
        let _ = tokio::time::timeout(Duration::from_millis(200), async {
            while let Some(item) = ws_rx.next().await {
                if matches!(item, Ok(Message::Close(_)) | Err(_)) {
                    break;
                }
            }
        })
        .await;
    }
}

/// Selects the RFC 6455 close code sent when the server terminates a WebSocket session:
/// - `CloseCode::Away (1001)` for slow-client eviction, server shutdown, graceful remote disable,
///   or HTTP listener rebind/shutdown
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
    if outbound.is_graceful_shutdown() {
        return CloseFrame {
            code: CloseCode::Away,
            reason: "remote access disabled".into(),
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
            supports_compression,
            initial_attach_size,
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
            supports_compression,
            initial_attach_size,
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
) -> TunnelHttpResponse {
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
        let mut resp_headers = HeaderMap::new();
        resp_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        resp_headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        resp_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return TunnelHttpResponse::new(StatusCode::NOT_FOUND, resp_headers, body);
    };

    let content_len = asset.body.len();
    let body = if method == Method::HEAD {
        Bytes::new()
    } else {
        Bytes::from(asset.body)
    };

    let mut resp_headers = HeaderMap::new();
    if let Ok(val) = HeaderValue::from_str(asset.content_type) {
        resp_headers.insert(header::CONTENT_TYPE, val);
    }
    if let Ok(val) = HeaderValue::from_str(&content_len.to_string()) {
        resp_headers.insert(header::CONTENT_LENGTH, val);
    }
    resp_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp_headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if asset.is_gzip {
        resp_headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }

    TunnelHttpResponse::new(StatusCode::OK, resp_headers, body)
}

fn validate_ws_upgrade_headers(headers: &HeaderMap, require_hop_by_hop: bool) -> Option<&str> {
    if require_hop_by_hop {
        if !has_header_token(headers, &header::CONNECTION, "upgrade") {
            return None;
        }
        if !has_header_token(headers, &header::UPGRADE, "websocket") {
            return None;
        }
    }
    let version = single_header_str(headers, &header::SEC_WEBSOCKET_VERSION).ok()??;
    if version.trim() != "13" {
        return None;
    }
    let key = single_header_str(headers, &header::SEC_WEBSOCKET_KEY).ok()??.trim();
    if key.is_empty()
        || key
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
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

fn into_hyper_response(resp: TunnelHttpResponse) -> Response<Full<Bytes>> {
    let mut out = Response::new(Full::new(resp.body));
    *out.status_mut() = resp.status;
    *out.headers_mut() = resp.headers;
    out
}

fn json_response(status: StatusCode, body: String) -> TunnelHttpResponse {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    TunnelHttpResponse::new(status, headers, Bytes::from(body))
}

fn json_error_response(status: StatusCode, message: &str) -> TunnelHttpResponse {
    let body = serde_json::json!({ "error": message }).to_string();
    json_response(status, body)
}

fn rate_limited_response(retry_after_secs: u64) -> TunnelHttpResponse {
    let body = serde_json::json!({
        "error": "too many attempts",
        "retry_after_secs": retry_after_secs,
    })
    .to_string();
    let mut resp = json_response(StatusCode::TOO_MANY_REQUESTS, body);
    if let Ok(val) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        resp.headers.insert(header::RETRY_AFTER, val);
    }
    resp
}

fn method_not_allowed(allow: &'static str) -> TunnelHttpResponse {
    let mut resp = json_error_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    resp.headers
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::manager::ServerOpts;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let mut rnd = [0u8; 4];
            let _ = getrandom::fill(&mut rnd);
            let path = std::env::temp_dir().join(format!(
                "dorat-http-unit-{label}-{}-{:02x}{:02x}{:02x}{:02x}",
                std::process::id(),
                rnd[0],
                rnd[1],
                rnd[2],
                rnd[3]
            ));
            std::fs::create_dir_all(&path).expect("create unit test temp dir");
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

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// `AsyncRead + AsyncWrite` wrapper that reads live server frames while silently
    /// discarding all client-to-server writes so a test client can observe server `Ping`
    /// and `Close` frames without auto-replying with `Pong` or hitting `BrokenPipe`.
    struct PassiveReadOnlyIo<S> {
        inner: S,
    }

    impl<S: AsyncRead + Unpin> AsyncRead for PassiveReadOnlyIo<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl<S: Unpin> AsyncWrite for PassiveReadOnlyIo<S> {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn test_ws_server_keepalive_ping_and_idle_disconnect() {
        let dir = TestDir::new("ws-heartbeat");
        let mgr = ServerManager::new(dir.opts()).expect("ServerManager::new");

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_ws = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let mut client_ws = WebSocketStream::from_raw_socket(
            PassiveReadOnlyIo { inner: client_io },
            Role::Client,
            None,
        )
        .await;

        let (client_id, outbound) = mgr.register_client(false, None);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let http_shutting_down = Arc::new(AtomicBool::new(false));

        let server_mgr = Arc::clone(&mgr);
        let server_task = tokio::spawn(async move {
            drive_websocket_session_with_timeouts(
                server_ws,
                client_id,
                outbound,
                WsAuth::RemoteDesktop,
                server_mgr,
                shutdown_rx,
                http_shutting_down,
                Duration::from_millis(40),
                Duration::from_millis(140),
            )
            .await;
        });

        // Client reads passively without replying Pong: must observe >=1 server RFC 6455 Ping
        // keepalive followed by CloseCode::Away (1001) once inbound liveness expires.
        let mut ping_count = 0usize;
        let mut close_code = None;
        loop {
            match tokio::time::timeout(Duration::from_secs(2), client_ws.next()).await {
                Ok(Some(Ok(Message::Ping(_)))) => {
                    ping_count += 1;
                }
                Ok(Some(Ok(Message::Close(Some(cf))))) => {
                    close_code = Some(cf.code);
                    break;
                }
                Ok(Some(Ok(Message::Close(None)))) | Ok(None) => break,
                Ok(Some(Err(e))) => panic!("unexpected WS read error while observing server: {e}"),
                Ok(Some(Ok(other))) => panic!("unexpected server WS frame: {other:?}"),
                Err(_) => panic!("timed out waiting for server keepalive Ping / liveness Close"),
            }
        }
        assert!(
            ping_count >= 1,
            "expected server to emit at least one RFC 6455 Ping keepalive on idle connection"
        );
        assert_eq!(
            close_code,
            Some(CloseCode::Away),
            "expected server to flush CloseCode::Away (1001) on inbound liveness timeout"
        );

        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("server WS session must terminate after inbound liveness timeout")
            .expect("server WS task join");

        mgr.shutdown();
    }
}
