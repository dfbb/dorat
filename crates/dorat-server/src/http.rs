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
    /// Local TCP HTTP/1.1 listener (loopback only, no reverse-proxy header trust).
    LocalTcp { peer_ip: IpAddr },
    /// In-process SSH reverse-forwarded HTTP/1.1 stream (`https://<public_hostname>`).
    SshTunnel { public_hostname: &'a str },
    /// In-process Cloudflare Quick Tunnel HTTP `DataStream` (`https://<public_hostname>`).
    CloudflareHttp { public_hostname: &'a str },
    /// In-process Cloudflare Quick Tunnel WebSocket `DataStream` (`https://<public_hostname>`).
    CloudflareWs { public_hostname: &'a str },
}

/// Transport-neutral inbound HTTP or WebSocket upgrade request passed to [`RemoteRequestPipeline::dispatch`].
pub struct InboundRequest<'a, B> {
    pub transport: RequestTransport<'a>,
    pub method: Method,
    pub path: &'a str,
    pub headers: &'a HeaderMap,
    pub body: B,
}

/// Result of dispatching a request through [`RemoteRequestPipeline`].
pub enum RequestOutcome {
    Respond(TunnelHttpResponse),
    UpgradeWs {
        response: TunnelHttpResponse,
        connection: UpgradedWsConnection,
    },
}

/// Registered WebSocket upgrade waiting for its transport I/O stream.
///
/// Dropping this value without calling [`Self::serve`] automatically calls
/// `ServerManager::disconnect_client` (e.g., if sending the `101` response or upgrade fails).
pub struct UpgradedWsConnection {
    guard: RegisteredClientGuard,
    outbound: ClientOutbound,
    ws_auth: WsAuth,
    shutdown_rx: watch::Receiver<bool>,
    shutting_down: Arc<AtomicBool>,
}

impl UpgradedWsConnection {
    pub async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(self, raw_io: S) {
        let _guard = self.guard;
        let mut ws_cfg = WebSocketConfig::default();
        ws_cfg.max_message_size = Some(MAX_FRAME_LEN);
        ws_cfg.max_frame_size = Some(MAX_FRAME_LEN);

        let ws_stream = WebSocketStream::from_raw_socket(raw_io, Role::Server, Some(ws_cfg)).await;
        drive_websocket_session(
            ws_stream,
            _guard.client_id,
            self.outbound,
            self.ws_auth,
            Arc::clone(&_guard.manager),
            self.shutdown_rx,
            self.shutting_down,
        )
        .await;
    }
}

/// Unified HTTP/WebSocket security pipeline shared by local TCP, SSH **Tunnel**,
/// and Cloudflare **Tunnel** transports.
#[derive(Clone)]
pub struct RemoteRequestPipeline {
    manager: Arc<ServerManager>,
    shutdown_rx: watch::Receiver<bool>,
    shutting_down: Arc<AtomicBool>,
    #[cfg(test)]
    after_ws_auth: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl RemoteRequestPipeline {
    pub fn new(
        manager: Arc<ServerManager>,
        shutdown_rx: watch::Receiver<bool>,
        shutting_down: Arc<AtomicBool>,
    ) -> Self {
        Self {
            manager,
            shutdown_rx,
            shutting_down,
            #[cfg(test)]
            after_ws_auth: None,
        }
    }

    #[cfg(test)]
    fn with_after_ws_auth(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.after_ws_auth = Some(hook);
        self
    }

    pub async fn dispatch<B>(&self, req: InboundRequest<'_, B>) -> RequestOutcome
    where
        B: hyper::body::Body + Send,
        B::Data: Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>> + Send,
    {
        // Stage 1: normalize transport provenance.
        let sec = extract_security_context(req.headers, req.transport, &self.manager);

        // Stage 2: CloudflareWs path guard + centralized OPTIONS preflight / bootstrap CORS scope.
        if matches!(req.transport, RequestTransport::CloudflareWs { .. }) && req.path != "/ws" {
            return RequestOutcome::Respond(json_error_response(
                StatusCode::NOT_FOUND,
                "unknown websocket endpoint",
            ));
        }

        let is_remote_api = req.path.starts_with("/_remote/");
        let apply_cors = is_remote_api || is_static_web_asset_path(req.path);
        if req.method == Method::OPTIONS && sec.bootstrap_origin_valid && apply_cors {
            return RequestOutcome::Respond(handle_cors_preflight(&sec));
        }

        // Stage 4: unified /ws auth, framing, pre-101 register_client, and TOCTOU recheck.
        if req.path == "/ws" {
            return self.dispatch_ws(req.transport, &req.method, req.headers, &sec);
        }

        // Stage 3: HTTP routes, pre-body Origin/CSRF checks, and bounded login body read.
        let mut resp = match req.path {
            "/_remote/status" => handle_remote_status(&req.method, &sec, &self.manager),
            "/_remote/login" => {
                handle_remote_login(req.body, &req.method, &sec, &self.manager).await
            }
            "/_remote/logout" => handle_remote_logout(&req.method, &sec, &self.manager),
            _ if is_remote_api => {
                json_error_response(StatusCode::NOT_FOUND, "unknown remote endpoint")
            }
            _ => handle_static_asset(&req.method, req.path, req.headers),
        };
        if apply_cors {
            apply_bootstrap_cors_headers(&mut resp, &sec);
        }
        RequestOutcome::Respond(resp)
    }

    fn dispatch_ws(
        &self,
        transport: RequestTransport<'_>,
        method: &Method,
        headers: &HeaderMap,
        sec: &RequestSecurityContext,
    ) -> RequestOutcome {
        if *method != Method::GET {
            return RequestOutcome::Respond(method_not_allowed("GET"));
        }

        let (ws_auth, selected_subprotocol) =
            match authenticate_ws_request(headers, sec, &self.manager) {
                Ok(auth) => auth,
                Err(resp) => return RequestOutcome::Respond(resp),
            };

        if matches!(transport, RequestTransport::CloudflareHttp { .. }) {
            return RequestOutcome::Respond(json_error_response(
                StatusCode::BAD_REQUEST,
                "invalid websocket upgrade request",
            ));
        }

        let require_hop_by_hop = !matches!(transport, RequestTransport::CloudflareWs { .. });
        let ws_key = match validate_ws_upgrade_headers(headers, require_hop_by_hop) {
            Some(key) => key.to_string(),
            None => {
                return RequestOutcome::Respond(json_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid websocket upgrade request",
                ));
            }
        };
        let accept_key = derive_accept_key(ws_key.as_bytes());

        // Register remote client BEFORE returning 101 so concurrent logout/password rotation
        // cannot miss this connection between handshake and stream handoff.
        let session_token = ws_auth.session_token();
        let (client_id, outbound) = self.manager.register_client(false, session_token.clone());

        #[cfg(test)]
        if let Some(ref hook) = self.after_ws_auth {
            hook();
        }

        if let Some(ref tok) = session_token
            && !self.manager.auth_guard().validate_session(tok)
        {
            self.manager.disconnect_client(client_id);
            return RequestOutcome::Respond(json_error_response(
                StatusCode::UNAUTHORIZED,
                "session revoked",
            ));
        }

        let response = build_ws_switching_protocols_response(&accept_key, selected_subprotocol);
        let connection = UpgradedWsConnection {
            guard: RegisteredClientGuard {
                manager: Arc::clone(&self.manager),
                client_id,
            },
            outbound,
            ws_auth,
            shutdown_rx: self.shutdown_rx.clone(),
            shutting_down: Arc::clone(&self.shutting_down),
        };
        RequestOutcome::UpgradeWs {
            response,
            connection,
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
        let pipeline = RemoteRequestPipeline::new(
            Arc::clone(&self.manager),
            self.shutdown_rx.clone(),
            Arc::clone(&self.tunnel_shutting_down),
        );
        Box::pin(async move {
            match pipeline
                .dispatch(InboundRequest {
                    transport: RequestTransport::CloudflareHttp {
                        public_hostname: &req.public_hostname,
                    },
                    method: req.method,
                    path: req.uri.path(),
                    headers: &req.headers,
                    body: Full::new(req.body),
                })
                .await
            {
                RequestOutcome::Respond(resp) => resp,
                RequestOutcome::UpgradeWs { response, .. } => response,
            }
        })
    }

    fn handle_websocket(
        &self,
        req: TunnelWsRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelWsDecision> + Send>> {
        let pipeline = RemoteRequestPipeline::new(
            Arc::clone(&self.manager),
            self.shutdown_rx.clone(),
            Arc::clone(&self.tunnel_shutting_down),
        );
        Box::pin(async move {
            match pipeline
                .dispatch(InboundRequest {
                    transport: RequestTransport::CloudflareWs {
                        public_hostname: &req.public_hostname,
                    },
                    method: req.method,
                    path: req.uri.path(),
                    headers: &req.headers,
                    body: Full::new(Bytes::new()),
                })
                .await
            {
                RequestOutcome::Respond(resp) => TunnelWsDecision::Reject(resp),
                RequestOutcome::UpgradeWs {
                    response,
                    connection,
                } => {
                    let on_upgraded: TunnelWsUpgradeFn =
                        Box::new(move |stream: QuicBidiStream| Box::pin(connection.serve(stream)));
                    TunnelWsDecision::Accept {
                        response,
                        on_upgraded,
                    }
                }
            }
        })
    }

    fn serve_http1_stream(
        &self,
        public_hostname: String,
        stream: TunnelIoStream,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let pipeline = RemoteRequestPipeline::new(
            Arc::clone(&self.manager),
            self.shutdown_rx.clone(),
            Arc::clone(&self.tunnel_shutting_down),
        );
        let shutdown_rx = self.shutdown_rx.clone();
        Box::pin(async move {
            serve_http1_stream(
                stream,
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                Some(public_hostname),
                pipeline,
                shutdown_rx,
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
    let pipeline = RemoteRequestPipeline::new(manager, shutdown_rx.clone(), http_shutting_down);
    serve_http1_stream(stream, peer_addr.ip(), None, pipeline, shutdown_rx).await;
}

async fn serve_http1_stream<S>(
    stream: S,
    peer_ip: IpAddr,
    ssh_public_hostname: Option<String>,
    pipeline: RemoteRequestPipeline,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let svc_hostname = ssh_public_hostname.clone();
    let service = service_fn(move |req: Request<Incoming>| {
        let pipeline = pipeline.clone();
        let hostname = svc_hostname.clone();
        async move {
            let (parts, body) = req.into_parts();
            let transport = match hostname.as_deref() {
                Some(public_hostname) => RequestTransport::SshTunnel { public_hostname },
                None => RequestTransport::LocalTcp { peer_ip },
            };
            let outcome = pipeline
                .dispatch(InboundRequest {
                    transport,
                    method: parts.method.clone(),
                    path: parts.uri.path(),
                    headers: &parts.headers,
                    body,
                })
                .await;
            let resp = match outcome {
                RequestOutcome::Respond(r) => into_hyper_response(r),
                RequestOutcome::UpgradeWs {
                    response,
                    connection,
                } => {
                    let upgrade_req = Request::from_parts(parts, ());
                    tokio::spawn(async move {
                        match hyper::upgrade::on(upgrade_req).await {
                            Ok(upgraded) => connection.serve(TokioIo::new(upgraded)).await,
                            Err(e) => {
                                tracing::debug!(error = %e, "HTTP upgrade to WebSocket failed");
                            }
                        }
                    });
                    into_hyper_response(response)
                }
            };
            Ok::<Response<Full<Bytes>>, Infallible>(resp)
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
                tracing::debug!(?ssh_public_hostname, %peer_ip, error = %e, "remote HTTP connection closed with error");
            }
        }
        _ = wait_for_shutdown(&mut shutdown_rx) => {
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(Duration::from_millis(250), conn.as_mut()).await;
        }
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
        RequestTransport::CloudflareHttp { public_hostname }
        | RequestTransport::CloudflareWs { public_hostname } => {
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
                    || out.token.is_some()
                {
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

async fn handle_remote_login<B>(
    body: B,
    method: &Method,
    sec: &RequestSecurityContext,
    manager: &ServerManager,
) -> TunnelHttpResponse
where
    B: hyper::body::Body + Send,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>> + Send,
{
    if method != Method::POST {
        return method_not_allowed("POST");
    }
    if !(sec.origin_valid || (sec.bootstrap_origin_valid && sec.has_bootstrap_header)) {
        tracing::debug!(client_ip = %sec.client_ip, "rejected /_remote/login due to invalid or missing Origin");
        return json_error_response(StatusCode::FORBIDDEN, "forbidden origin");
    }

    let collected = match tokio::time::timeout(
        LOGIN_BODY_READ_TIMEOUT,
        Limited::new(body, MAX_LOGIN_BODY_BYTES).collect(),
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

    #[tokio::test]
    async fn test_pipeline_dispatch_matrix_across_all_four_transports() {
        use dorat_core::protocol::ServerControl;
        use dorat_core::security::{PER_IP_MAX_FAILS, SESSION_COOKIE_NAME};

        const PW: &str = "correct-horse-battery-staple-99";
        const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
        const EXPECTED_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

        let dir = TestDir::new("pipeline-matrix");
        let mgr = ServerManager::new(dir.opts()).expect("ServerManager::new");
        mgr.auth_guard().update_password(PW);
        let tok = mgr.auth_guard().issue_session().unwrap();
        let (_tx, rx) = watch::channel(false);
        let pipeline = RemoteRequestPipeline::new(
            Arc::clone(&mgr),
            rx,
            Arc::new(AtomicBool::new(false)),
        );

        let local_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let host = "demo.trycloudflare.com";
        let cookie_pair = format!("{SESSION_COOKIE_NAME}={tok}");
        let login_json = serde_json::json!({ "password": PW }).to_string();
        let transports = [
            ("local", RequestTransport::LocalTcp { peer_ip: local_ip }, "127.0.0.1:8080", "http://127.0.0.1:8080", true),
            ("ssh", RequestTransport::SshTunnel { public_hostname: host }, host, "https://demo.trycloudflare.com", false),
            ("cf_http", RequestTransport::CloudflareHttp { public_hostname: host }, host, "https://demo.trycloudflare.com", false),
            ("cf_ws", RequestTransport::CloudflareWs { public_hostname: host }, host, "https://demo.trycloudflare.com", false),
        ];

        for (label, transport, host_hdr, same_origin, is_local_tcp) in transports {
            let is_cf_ws = matches!(transport, RequestTransport::CloudflareWs { .. });
            let is_cf_http = matches!(transport, RequestTransport::CloudflareHttp { .. });

            // 1. OPTIONS preflight & bootstrap CORS envelope (zero credentials).
            for path in ["/_remote/login", "/_remote/status", "/_remote/logout", "/index.html"] {
                let mut opt_headers = HeaderMap::new();
                opt_headers.insert(header::ORIGIN, HeaderValue::from_static(LIVECODES_SANDBOX_ORIGIN));
                let RequestOutcome::Respond(opt_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::OPTIONS,
                        path,
                        headers: &opt_headers,
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond on OPTIONS {path}");
                };
                if is_cf_ws {
                    assert_eq!(opt_resp.status, StatusCode::NOT_FOUND, "{label}: cf_ws rejects non-/ws");
                } else {
                    assert_eq!(opt_resp.status, StatusCode::NO_CONTENT, "{label}: preflight 204 for {path}");
                    assert_eq!(
                        opt_resp.headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
                        LIVECODES_SANDBOX_ORIGIN
                    );
                    assert!(opt_resp.headers.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
                    let allow_hdrs = opt_resp
                        .headers
                        .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                        .unwrap()
                        .to_str()
                        .unwrap();
                    assert!(allow_hdrs.contains("Authorization") && allow_hdrs.contains("X-Dorat-Bootstrap"));
                }
            }

            if !is_cf_ws {
                // Untrusted origin OPTIONS preflight must not return 204 or ACAO.
                let mut evil_opt = HeaderMap::new();
                evil_opt.insert(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
                let RequestOutcome::Respond(evil_opt_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::OPTIONS,
                        path: "/_remote/login",
                        headers: &evil_opt,
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond on evil OPTIONS");
                };
                assert_ne!(evil_opt_resp.status, StatusCode::NO_CONTENT, "{label}");
                assert!(evil_opt_resp.headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{label}");

                // 2. Pre-body Origin/CSRF check rejects missing/empty/null/wrong-scheme/wrong-port before oversized login body.
                let bad_origins: &[Option<&str>] = if is_local_tcp {
                    &[None, Some(""), Some("null"), Some("http://evil.example"), Some("https://127.0.0.1:8080")]
                } else {
                    &[None, Some(""), Some("null"), Some("https://evil.example"), Some("http://demo.trycloudflare.com"), Some("https://demo.trycloudflare.com:8443")]
                };
                for bad_origin in bad_origins {
                    let mut bad_headers = HeaderMap::new();
                    bad_headers.insert(header::HOST, HeaderValue::from_static(host_hdr));
                    bad_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
                    if let Some(o) = bad_origin {
                        bad_headers.insert(header::ORIGIN, HeaderValue::from_str(o).unwrap());
                    }
                    let RequestOutcome::Respond(bad_resp) = pipeline
                        .dispatch(InboundRequest {
                            transport,
                            method: Method::POST,
                            path: "/_remote/login",
                            headers: &bad_headers,
                            body: Full::new(Bytes::from(vec![b'a'; MAX_LOGIN_BODY_BYTES + 100])),
                        })
                        .await
                    else {
                        panic!("{label}: expected Respond");
                    };
                    assert_eq!(bad_resp.status, StatusCode::FORBIDDEN, "{label}: bad Origin {bad_origin:?} checked before body");
                }

                // 3. Valid Origin + oversized login body -> 413.
                let mut ok_headers = HeaderMap::new();
                ok_headers.insert(header::HOST, HeaderValue::from_static(host_hdr));
                ok_headers.insert(header::ORIGIN, HeaderValue::from_str(same_origin).unwrap());
                let RequestOutcome::Respond(big_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::POST,
                        path: "/_remote/login",
                        headers: &ok_headers,
                        body: Full::new(Bytes::from(vec![b'a'; MAX_LOGIN_BODY_BYTES + 1])),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond");
                };
                assert_eq!(big_resp.status, StatusCode::PAYLOAD_TOO_LARGE, "{label}: login body limit");

                // 4. Same-origin cookie login (+ spoofed X-Forwarded-Proto on local, uppercase+:443 on tunnel).
                let mut login_hdrs = HeaderMap::new();
                login_hdrs.insert(header::HOST, HeaderValue::from_static(host_hdr));
                login_hdrs.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
                if is_local_tcp {
                    login_hdrs.insert(header::ORIGIN, HeaderValue::from_str(same_origin).unwrap());
                    login_hdrs.insert("x-forwarded-proto", HeaderValue::from_static("https"));
                } else {
                    login_hdrs.insert(header::ORIGIN, HeaderValue::from_static("https://DEMO.TryCloudflare.COM:443"));
                }
                let RequestOutcome::Respond(login_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::POST,
                        path: "/_remote/login",
                        headers: &login_hdrs,
                        body: Full::new(Bytes::from(login_json.clone())),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond on login");
                };
                assert_eq!(login_resp.status, StatusCode::OK, "{label}: cookie login");
                let set_cookie = login_resp.headers.get(header::SET_COOKIE).unwrap().to_str().unwrap();
                assert!(set_cookie.contains(SESSION_COOKIE_NAME) && set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Lax"));
                assert_eq!(set_cookie.contains("Secure"), !is_local_tcp, "{label}: Secure flag mismatch: {set_cookie}");
                let login_body_json: serde_json::Value = serde_json::from_slice(&login_resp.body).unwrap();
                assert!(login_body_json.get("session_token").is_none(), "{label}: cookie login must not expose session_token");

                // 5. Bootstrap cross-origin login requires X-Dorat-Bootstrap: 1 and issues bearer token without cookie.
                let mut bs_no_hdr = HeaderMap::new();
                bs_no_hdr.insert(header::HOST, HeaderValue::from_static(host_hdr));
                bs_no_hdr.insert(header::ORIGIN, HeaderValue::from_static(LIVECODES_SANDBOX_ORIGIN));
                bs_no_hdr.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
                let RequestOutcome::Respond(no_bs_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::POST,
                        path: "/_remote/login",
                        headers: &bs_no_hdr,
                        body: Full::new(Bytes::from(login_json.clone())),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond");
                };
                assert_eq!(no_bs_resp.status, StatusCode::FORBIDDEN, "{label}: missing X-Dorat-Bootstrap");

                let mut bs_hdr = bs_no_hdr;
                bs_hdr.insert("x-dorat-bootstrap", HeaderValue::from_static("1"));
                let RequestOutcome::Respond(bs_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::POST,
                        path: "/_remote/login",
                        headers: &bs_hdr,
                        body: Full::new(Bytes::from(login_json.clone())),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond");
                };
                assert_eq!(bs_resp.status, StatusCode::OK, "{label}: bootstrap login");
                assert!(bs_resp.headers.get(header::SET_COOKIE).is_none());
                assert!(bs_resp.headers.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
                assert_eq!(bs_resp.headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(), LIVECODES_SANDBOX_ORIGIN);
                let bearer_tok = serde_json::from_slice::<serde_json::Value>(&bs_resp.body).unwrap()["session_token"]
                    .as_str()
                    .unwrap()
                    .to_string();

                // 6. /_remote/status: Cache-Control: no-store, Bearer accepted on bootstrap origin, Cookie ignored on bootstrap origin.
                let mut st_cookie = HeaderMap::new();
                st_cookie.insert(header::HOST, HeaderValue::from_static(host_hdr));
                st_cookie.insert(header::COOKIE, HeaderValue::from_str(&cookie_pair).unwrap());
                let RequestOutcome::Respond(st_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::GET,
                        path: "/_remote/status",
                        headers: &st_cookie,
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond");
                };
                assert_eq!(st_resp.headers.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()), Some("no-store"));
                let st_json: serde_json::Value = serde_json::from_slice(&st_resp.body).unwrap();
                assert_eq!(st_json["authenticated"], true, "{label}");
                assert!(st_json["theme"].is_object(), "{label}");

                let mut st_bearer = HeaderMap::new();
                st_bearer.insert(header::ORIGIN, HeaderValue::from_static(LIVECODES_SANDBOX_ORIGIN));
                st_bearer.insert(header::AUTHORIZATION, HeaderValue::from_str(&format!("Bearer {bearer_tok}")).unwrap());
                let RequestOutcome::Respond(st_b_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::GET,
                        path: "/_remote/status",
                        headers: &st_bearer,
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond");
                };
                assert!(st_b_resp.headers.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
                assert_eq!(serde_json::from_slice::<serde_json::Value>(&st_b_resp.body).unwrap()["authenticated"], true, "{label}");

                let mut st_csrf = st_cookie;
                st_csrf.insert(header::ORIGIN, HeaderValue::from_static(LIVECODES_SANDBOX_ORIGIN));
                let RequestOutcome::Respond(st_csrf_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::GET,
                        path: "/_remote/status",
                        headers: &st_csrf,
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond");
                };
                assert_eq!(serde_json::from_slice::<serde_json::Value>(&st_csrf_resp.body).unwrap()["authenticated"], false, "{label}");

                // 7. /_remote/logout rejects missing/evil Origin; Bearer logout leaves Cookie session alive.
                let RequestOutcome::Respond(lo_no_org) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::POST,
                        path: "/_remote/logout",
                        headers: &HeaderMap::new(),
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond");
                };
                assert_eq!(lo_no_org.status, StatusCode::FORBIDDEN, "{label}: logout missing Origin");

                let mut lo_bearer = st_bearer.clone();
                lo_bearer.insert(header::COOKIE, HeaderValue::from_str(&cookie_pair).unwrap());
                let RequestOutcome::Respond(lo_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::POST,
                        path: "/_remote/logout",
                        headers: &lo_bearer,
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond");
                };
                assert_eq!(lo_resp.status, StatusCode::OK, "{label}: bearer logout");
                assert!(!mgr.auth_guard().validate_session(&bearer_tok), "{label}: bearer revoked");
                assert!(mgr.auth_guard().validate_session(&tok), "{label}: cookie preserved");

                // 8. Static asset emits CORS + Vary: origin without ACAC.
                let mut idx_hdrs = HeaderMap::new();
                idx_hdrs.insert(header::ORIGIN, HeaderValue::from_static(LIVECODES_SANDBOX_ORIGIN));
                let RequestOutcome::Respond(idx_resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::GET,
                        path: "/index.html",
                        headers: &idx_hdrs,
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label}: expected Respond");
                };
                assert_eq!(idx_resp.status, StatusCode::OK, "{label}: /index.html");
                assert_eq!(idx_resp.headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(), LIVECODES_SANDBOX_ORIGIN);
                assert!(idx_resp.headers.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());
                assert!(idx_resp.headers.get(header::VARY).unwrap().to_str().unwrap().to_ascii_lowercase().contains("origin"));
            }

            // 9. Unauthenticated /ws MUST be rejected with 401 across all 4 transports.
            let mut unauth_ws = HeaderMap::new();
            unauth_ws.insert(header::HOST, HeaderValue::from_static(host_hdr));
            unauth_ws.insert(header::ORIGIN, HeaderValue::from_str(same_origin).unwrap());
            unauth_ws.insert(header::SEC_WEBSOCKET_KEY, HeaderValue::from_static(WS_KEY));
            unauth_ws.insert(header::SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
            if !is_cf_ws {
                unauth_ws.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
                unauth_ws.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
            }
            let RequestOutcome::Respond(unauth_resp) = pipeline
                .dispatch(InboundRequest {
                    transport,
                    method: Method::GET,
                    path: "/ws",
                    headers: &unauth_ws,
                    body: Full::new(Bytes::new()),
                })
                .await
            else {
                panic!("{label}: unauthenticated /ws must not upgrade");
            };
            assert_eq!(unauth_resp.status, StatusCode::UNAUTHORIZED, "{label}: unauthenticated /ws");

            // 10. /ws CSRF & non-fallback credential rules across all 4 transports.
            let mut ws_cookie_bad_origin = unauth_ws.clone();
            ws_cookie_bad_origin.insert(header::ORIGIN, HeaderValue::from_static(LIVECODES_SANDBOX_ORIGIN));
            ws_cookie_bad_origin.insert(header::COOKIE, HeaderValue::from_str(&cookie_pair).unwrap());
            let RequestOutcome::Respond(r) = pipeline
                .dispatch(InboundRequest {
                    transport,
                    method: Method::GET,
                    path: "/ws",
                    headers: &ws_cookie_bad_origin,
                    body: Full::new(Bytes::new()),
                })
                .await
            else {
                panic!("{label}: cross-origin cookie WS must reject");
            };
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{label}: cross-origin cookie WS");

            let mut ws_bad_pw_with_cookie = unauth_ws.clone();
            ws_bad_pw_with_cookie.insert(header::COOKIE, HeaderValue::from_str(&cookie_pair).unwrap());
            ws_bad_pw_with_cookie.insert(
                dorat_core::security::REMOTE_PASSWORD_HEADER,
                HeaderValue::from_static("wrong-password-123456"),
            );
            let RequestOutcome::Respond(r) = pipeline
                .dispatch(InboundRequest {
                    transport,
                    method: Method::GET,
                    path: "/ws",
                    headers: &ws_bad_pw_with_cookie,
                    body: Full::new(Bytes::new()),
                })
                .await
            else {
                panic!("{label}: bad X-Remote-Password must not fall back to Cookie");
            };
            assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{label}: bad pw + cookie");

            let mut ws_bad_subproto = unauth_ws.clone();
            ws_bad_subproto.insert(header::ORIGIN, HeaderValue::from_static(LIVECODES_SANDBOX_ORIGIN));
            ws_bad_subproto.insert(header::COOKIE, HeaderValue::from_str(&cookie_pair).unwrap());
            ws_bad_subproto.insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_static("dorat.v1, dorat.token.not-valid"),
            );
            let RequestOutcome::Respond(r) = pipeline
                .dispatch(InboundRequest {
                    transport,
                    method: Method::GET,
                    path: "/ws",
                    headers: &ws_bad_subproto,
                    body: Full::new(Bytes::new()),
                })
                .await
            else {
                panic!("{label}: invalid subprotocol token must not fall back to Cookie");
            };
            assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{label}: bad subprotocol + cookie");

            if !is_local_tcp {
                for bad_origin in [None, Some("https://evil.example"), Some("http://demo.trycloudflare.com")] {
                    let mut ws_pw_bad = unauth_ws.clone();
                    ws_pw_bad.remove(header::ORIGIN);
                    if let Some(o) = bad_origin {
                        ws_pw_bad.insert(header::ORIGIN, HeaderValue::from_static(o));
                    }
                    ws_pw_bad.insert(
                        dorat_core::security::REMOTE_PASSWORD_HEADER,
                        HeaderValue::from_static(PW),
                    );
                    let RequestOutcome::Respond(r) = pipeline
                        .dispatch(InboundRequest {
                            transport,
                            method: Method::GET,
                            path: "/ws",
                            headers: &ws_pw_bad,
                            body: Full::new(Bytes::new()),
                        })
                        .await
                    else {
                        panic!("{label}: tunnel password WS must reject bad Origin {bad_origin:?}");
                    };
                    assert_eq!(r.status, StatusCode::FORBIDDEN, "{label}: tunnel pw bad Origin {bad_origin:?}");
                }
            }

            // 11. Valid bootstrap subprotocol WS framing & RFC 6455 headers.
            let mut ws_subproto = unauth_ws.clone();
            ws_subproto.insert(header::ORIGIN, HeaderValue::from_static(LIVECODES_SANDBOX_ORIGIN));
            ws_subproto.insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_str(&format!("dorat.v1, dorat.token.{tok}")).unwrap(),
            );
            let sub_out = pipeline
                .dispatch(InboundRequest {
                    transport,
                    method: Method::GET,
                    path: "/ws",
                    headers: &ws_subproto,
                    body: Full::new(Bytes::new()),
                })
                .await;
            match (is_cf_http, sub_out) {
                (true, RequestOutcome::Respond(r)) => {
                    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{label}: cf_http never upgrades");
                }
                (false, RequestOutcome::UpgradeWs { response, connection }) => {
                    assert_eq!(response.status, StatusCode::SWITCHING_PROTOCOLS, "{label}");
                    assert_eq!(response.headers.get(header::SEC_WEBSOCKET_PROTOCOL).unwrap(), "dorat.v1");
                    assert_eq!(response.headers.get(header::SEC_WEBSOCKET_ACCEPT).unwrap(), EXPECTED_ACCEPT);
                    assert_eq!(response.headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
                    drop(connection);
                    assert_eq!(mgr.remote_client_count(), 0, "{label}: drop releases slot");
                }
                _ => panic!("{label}: unexpected subprotocol /ws outcome"),
            }

            // 12. Valid Cookie /ws framing (plus missing key & bad version -> 400).
            if !is_cf_http {
                let mut no_key = unauth_ws.clone();
                no_key.remove(header::SEC_WEBSOCKET_KEY);
                no_key.insert(header::COOKIE, HeaderValue::from_str(&cookie_pair).unwrap());
                let RequestOutcome::Respond(r) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::GET,
                        path: "/ws",
                        headers: &no_key,
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label}: missing WS key must reject");
                };
                assert_eq!(r.status, StatusCode::BAD_REQUEST, "{label}: missing key");

                let mut bad_ver = unauth_ws.clone();
                bad_ver.insert(header::SEC_WEBSOCKET_VERSION, HeaderValue::from_static("12"));
                bad_ver.insert(header::COOKIE, HeaderValue::from_str(&cookie_pair).unwrap());
                let RequestOutcome::Respond(r) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::GET,
                        path: "/ws",
                        headers: &bad_ver,
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label}: bad WS version must reject");
                };
                assert_eq!(r.status, StatusCode::BAD_REQUEST, "{label}: bad version");
            }

            let mut ws_headers = unauth_ws;
            ws_headers.insert(header::COOKIE, HeaderValue::from_str(&cookie_pair).unwrap());
            let ws_out = pipeline
                .dispatch(InboundRequest {
                    transport,
                    method: Method::GET,
                    path: "/ws",
                    headers: &ws_headers,
                    body: Full::new(Bytes::new()),
                })
                .await;
            match (is_cf_http, ws_out) {
                (true, RequestOutcome::Respond(r)) => {
                    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{label}: cf_http never upgrades");
                }
                (false, RequestOutcome::UpgradeWs { response, connection }) => {
                    assert_eq!(response.status, StatusCode::SWITCHING_PROTOCOLS, "{label}");
                    drop(connection);
                    assert_eq!(mgr.remote_client_count(), 0, "{label}: drop releases slot");
                }
                _ => panic!("{label}: unexpected /ws dispatch outcome"),
            }
        }

        // 13. Per-IP rate-limit provenance (fresh manager so prior /ws probes don't share buckets):
        //     CF-Connecting-IP isolated on CloudflareHttp; X-Forwarded-For ignored (0.0.0.0) on
        //     SshTunnel; forged X-Forwarded-Host/Proto ignored on LocalTcp.
        let rl_dir = TestDir::new("pipeline-matrix-rl");
        let rl_mgr = ServerManager::new(rl_dir.opts()).expect("ServerManager::new");
        rl_mgr.auth_guard().update_password(PW);
        let (_rl_tx, rl_rx) = watch::channel(false);
        let rl_pipeline = RemoteRequestPipeline::new(
            Arc::clone(&rl_mgr),
            rl_rx,
            Arc::new(AtomicBool::new(false)),
        );
        for _ in 0..PER_IP_MAX_FAILS {
            let mut h = HeaderMap::new();
            h.insert(header::ORIGIN, HeaderValue::from_static("https://demo.trycloudflare.com"));
            h.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.77"));
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
            let RequestOutcome::Respond(r) = rl_pipeline
                .dispatch(InboundRequest {
                    transport: RequestTransport::CloudflareHttp { public_hostname: host },
                    method: Method::POST,
                    path: "/_remote/login",
                    headers: &h,
                    body: Full::new(Bytes::from_static(br#"{"password":"wrong-password-1234"}"#)),
                })
                .await
            else {
                panic!("expected Respond");
            };
            assert_eq!(r.status, StatusCode::UNAUTHORIZED);
        }
        let mut cf_rl = HeaderMap::new();
        cf_rl.insert(header::ORIGIN, HeaderValue::from_static("https://demo.trycloudflare.com"));
        cf_rl.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.77"));
        cf_rl.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let RequestOutcome::Respond(r) = rl_pipeline
            .dispatch(InboundRequest {
                transport: RequestTransport::CloudflareHttp { public_hostname: host },
                method: Method::POST,
                path: "/_remote/login",
                headers: &cf_rl,
                body: Full::new(Bytes::from(login_json.clone())),
            })
            .await
        else {
            panic!("expected Respond");
        };
        assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(r.headers.contains_key(header::RETRY_AFTER));
        cf_rl.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.78"));
        let RequestOutcome::Respond(r) = rl_pipeline
            .dispatch(InboundRequest {
                transport: RequestTransport::CloudflareHttp { public_hostname: host },
                method: Method::POST,
                path: "/_remote/login",
                headers: &cf_rl,
                body: Full::new(Bytes::from(login_json.clone())),
            })
            .await
        else {
            panic!("expected Respond");
        };
        assert_eq!(r.status, StatusCode::OK);

        // SshTunnel buckets spoofed X-Forwarded-For under 0.0.0.0.
        for _ in 0..PER_IP_MAX_FAILS {
            let mut h = HeaderMap::new();
            h.insert(header::ORIGIN, HeaderValue::from_static("https://demo.trycloudflare.com"));
            h.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
            let RequestOutcome::Respond(r) = rl_pipeline
                .dispatch(InboundRequest {
                    transport: RequestTransport::SshTunnel { public_hostname: host },
                    method: Method::POST,
                    path: "/_remote/login",
                    headers: &h,
                    body: Full::new(Bytes::from_static(br#"{"password":"wrong-password-1234"}"#)),
                })
                .await
            else {
                panic!("expected Respond");
            };
            assert_eq!(r.status, StatusCode::UNAUTHORIZED);
        }
        assert!(matches!(
            rl_mgr.auth_guard().verify_password(IpAddr::V4(Ipv4Addr::UNSPECIFIED), PW),
            AuthResult::RateLimited { .. }
        ));
        assert_eq!(rl_mgr.auth_guard().verify_password(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), PW), AuthResult::Allowed);

        // LocalTcp rejects forged X-Forwarded-Host/Proto.
        let mut forged_local = HeaderMap::new();
        forged_local.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        forged_local.insert(header::ORIGIN, HeaderValue::from_static("https://term.example.com"));
        forged_local.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        forged_local.insert("x-forwarded-host", HeaderValue::from_static("term.example.com"));
        let RequestOutcome::Respond(r) = rl_pipeline
            .dispatch(InboundRequest {
                transport: RequestTransport::LocalTcp { peer_ip: local_ip },
                method: Method::POST,
                path: "/_remote/login",
                headers: &forged_local,
                body: Full::new(Bytes::from(login_json)),
            })
            .await
        else {
            panic!("expected Respond");
        };
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        rl_mgr.shutdown();

        // 14. Web cookie WS cannot spoof LocalDesktop or RemoteDesktop: UpdateHostConfig MUST return "forbidden".
        for spoofed_kind in [ClientKind::LocalDesktop, ClientKind::RemoteDesktop] {
            let mut ws_headers = HeaderMap::new();
            ws_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
            ws_headers.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:8080"));
            ws_headers.insert(header::COOKIE, HeaderValue::from_str(&cookie_pair).unwrap());
            ws_headers.insert(header::SEC_WEBSOCKET_KEY, HeaderValue::from_static(WS_KEY));
            ws_headers.insert(header::SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
            ws_headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
            ws_headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
            let RequestOutcome::UpgradeWs { connection, .. } = pipeline
                .dispatch(InboundRequest {
                    transport: RequestTransport::LocalTcp { peer_ip: local_ip },
                    method: Method::GET,
                    path: "/ws",
                    headers: &ws_headers,
                    body: Full::new(Bytes::new()),
                })
                .await
            else {
                panic!("expected UpgradeWs");
            };
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let serve_task = tokio::spawn(connection.serve(server_io));
            let mut client_ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
            let spoof_hello = WireFrame::client_control(&ClientControl::Hello {
                protocol_version: dorat_core::protocol::PROTOCOL_VERSION,
                client_kind: spoofed_kind,
                vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
                supports_snapshot: false,
                dark: Some(true),
                supports_compression: false,
                initial_attach_size: None,
            })
            .unwrap();
            let update_cfg = WireFrame::client_control(&ClientControl::UpdateHostConfig {
                patches: Vec::new(),
            })
            .unwrap();
            let ping = WireFrame::client_control(&ClientControl::Ping { nonce: 99 }).unwrap();
            for frame in [spoof_hello, update_cfg, ping] {
                client_ws
                    .send(Message::Binary(try_encode_frame(&frame).unwrap()))
                    .await
                    .unwrap();
            }

            let mut saw_forbidden = false;
            while let Ok(Some(Ok(msg))) =
                tokio::time::timeout(Duration::from_secs(2), client_ws.next()).await
            {
                let Message::Binary(bin) = msg else { continue };
                for frame in decode_wire_packet(&bin).unwrap() {
                    match frame.parse_server_control().ok().flatten() {
                        Some(ServerControl::Error { code, .. }) if code == "forbidden" => {
                            saw_forbidden = true;
                        }
                        Some(ServerControl::Pong { nonce: 99 }) => break,
                        _ => {}
                    }
                }
                if saw_forbidden {
                    break;
                }
            }
            assert!(
                saw_forbidden,
                "cookie WS claiming {spoofed_kind:?} must be clamped to Web and rejected on UpdateHostConfig"
            );
            let _ = client_ws.close(None).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), serve_task).await;
        }

        mgr.shutdown();
    }

    #[tokio::test]
    async fn test_pipeline_ws_toctou_revocation_recheck_releases_slot() {
        use dorat_core::security::SESSION_COOKIE_NAME;

        const PW: &str = "correct-horse-battery-staple-99";
        let local_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let host = "demo.trycloudflare.com";
        let transports = [
            ("local", RequestTransport::LocalTcp { peer_ip: local_ip }, "127.0.0.1:8080", "http://127.0.0.1:8080"),
            ("ssh", RequestTransport::SshTunnel { public_hostname: host }, host, "https://demo.trycloudflare.com"),
            ("cf_ws", RequestTransport::CloudflareWs { public_hostname: host }, host, "https://demo.trycloudflare.com"),
        ];

        for (label, transport, host_hdr, same_origin) in transports {
            for clear_password in [false, true] {
                let dir = TestDir::new("pipeline-toctou");
                let mgr = ServerManager::new(dir.opts()).expect("ServerManager::new");
                mgr.auth_guard().update_password(PW);
                let tok = mgr.auth_guard().issue_session().unwrap();
                let (_tx, rx) = watch::channel(false);
                let hook_mgr = Arc::clone(&mgr);
                let hook_tok = tok.clone();
                let pipeline = RemoteRequestPipeline::new(
                    Arc::clone(&mgr),
                    rx,
                    Arc::new(AtomicBool::new(false)),
                )
                .with_after_ws_auth(Arc::new(move || {
                    if clear_password {
                        hook_mgr.auth_guard().update_password("");
                    } else {
                        hook_mgr.auth_guard().revoke_session(&hook_tok);
                    }
                }));

                let mut headers = HeaderMap::new();
                headers.insert(header::HOST, HeaderValue::from_static(host_hdr));
                headers.insert(header::ORIGIN, HeaderValue::from_str(same_origin).unwrap());
                headers.insert(
                    header::COOKIE,
                    HeaderValue::from_str(&format!("{SESSION_COOKIE_NAME}={tok}")).unwrap(),
                );
                headers.insert(header::SEC_WEBSOCKET_KEY, HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="));
                headers.insert(header::SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
                if !matches!(transport, RequestTransport::CloudflareWs { .. }) {
                    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
                    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
                }

                let RequestOutcome::Respond(resp) = pipeline
                    .dispatch(InboundRequest {
                        transport,
                        method: Method::GET,
                        path: "/ws",
                        headers: &headers,
                        body: Full::new(Bytes::new()),
                    })
                    .await
                else {
                    panic!("{label} (clear_password={clear_password}): TOCTOU revocation must reject upgrade");
                };
                assert_eq!(resp.status, StatusCode::UNAUTHORIZED, "{label} (clear_password={clear_password})");
                let body_json: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
                assert_eq!(body_json["error"], "session revoked", "{label} (clear_password={clear_password})");
                assert_eq!(mgr.remote_client_count(), 0, "{label} (clear_password={clear_password}): slot must be released");
                mgr.shutdown();
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_pipeline_login_body_timeout_returns_408() {
        let dir = TestDir::new("pipeline-timeout");
        let mgr = ServerManager::new(dir.opts()).expect("ServerManager::new");
        let (_tx, rx) = watch::channel(false);
        let pipeline = RemoteRequestPipeline::new(
            Arc::clone(&mgr),
            rx,
            Arc::new(AtomicBool::new(false)),
        );
        struct HangingBody;
        impl hyper::body::Body for HangingBody {
            type Data = Bytes;
            type Error = Infallible;
            fn poll_frame(
                self: Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
                std::task::Poll::Pending
            }
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        headers.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:8080"));
        let fut = pipeline.dispatch(InboundRequest {
            transport: RequestTransport::LocalTcp {
                peer_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            },
            method: Method::POST,
            path: "/_remote/login",
            headers: &headers,
            body: HangingBody,
        });
        let (res, ()) = tokio::join!(fut, async {
            tokio::task::yield_now().await;
            tokio::time::advance(LOGIN_BODY_READ_TIMEOUT).await;
        });
        let RequestOutcome::Respond(resp) = res else {
            panic!("expected Respond");
        };
        assert_eq!(resp.status, StatusCode::REQUEST_TIMEOUT);
        mgr.shutdown();
    }
}
