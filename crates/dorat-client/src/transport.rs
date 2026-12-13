//! Client transport layer supporting local IPC (Unix Domain Socket on macOS/Unix,
//! Named Pipe with server-SID verification on Windows) and remote WebSocket over
//! platform-native TLS (`tokio-tungstenite` + `native-tls` -> `Security.framework`/`SChannel`).

use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use dorat_core::local_ipc_endpoint;
use dorat_core::protocol::{
    MAX_FRAME_LEN, MAX_WIRE_BATCH_FRAMES, ProtocolError, WireFrame, decode_wire_packet,
    encode_wire_packet, read_ipc_frame, try_encode_frame, write_ipc_frame,
};
use dorat_core::security::{NormalizedRemoteUrl, REMOTE_PASSWORD_HEADER};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use thiserror::Error;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue, ORIGIN};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config};

#[derive(Clone, PartialEq, Eq)]
pub enum Endpoint {
    Local {
        state_dir: PathBuf,
    },
    Remote {
        url: NormalizedRemoteUrl,
        password: String,
    },
}

impl Endpoint {
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Local { state_dir } => format!("local ({})", state_dir.display()),
            Self::Remote { url, .. } => url.http_base.clone(),
        }
    }
}

/// Custom `Debug` strictly redacts `password` so secrets never leak to logs or panic traces.
impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local { state_dir } => f
                .debug_struct("Endpoint::Local")
                .field("state_dir", state_dir)
                .finish(),
            Self::Remote { url, .. } => f
                .debug_struct("Endpoint::Remote")
                .field("url", url)
                .field("password", &"<redacted>")
                .finish(),
        }
    }
}

/// Observable connection stage for remote login and local fallback progress modals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteConnectStage {
    /// DNS lookup + TCP connect.
    Dialing,
    /// TLS handshake + HTTP WebSocket upgrade & password verification.
    Authenticating,
    /// `Hello` -> `Welcome` -> first `StateSnapshot`.
    Syncing,
    /// Spawning or connecting to the local `dorat server` during fallback/logout.
    StartingLocal,
}

impl RemoteConnectStage {
    pub const fn default_progress_pct(self) -> u8 {
        match self {
            Self::Dialing => 20,
            Self::Authenticating => 55,
            Self::Syncing => 85,
            Self::StartingLocal => 60,
        }
    }
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("invalid websocket request: {0}")]
    InvalidRequest(String),
    #[error("native TLS error: {0}")]
    Tls(String),
    #[error("remote HTTP error (status {status}): {detail}")]
    HttpStatus { status: u16, detail: String },
    #[error("remote closed connection (code {code:?}): {reason}")]
    RemoteClosed { code: Option<u16>, reason: String },
    #[error("websocket error: {0}")]
    WebSocket(String),
    #[error("local IPC server identity check failed: {0}")]
    ServerIdentityMismatch(String),
    #[error("transport closed")]
    Closed,
    #[error("reconnect failed after maximum attempts: {0}")]
    ReconnectExhausted(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub initial_delay: Duration,
    pub max_delay: Duration,
    pub max_attempts: Option<u32>,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(10),
            max_attempts: None,
        }
    }
}

impl ReconnectPolicy {
    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let shift = attempt.min(10);
        let mult = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        self.initial_delay
            .saturating_mul(mult)
            .min(self.max_delay)
    }
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

enum InnerTransport {
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    #[cfg(windows)]
    NamedPipe(tokio::net::windows::named_pipe::NamedPipeClient),
    WebSocket(Box<WsStream>),
}

pub struct ClientTransport {
    inner: InnerTransport,
}

impl ClientTransport {
    /// Connects to either a local IPC daemon or a remote WebSocket server using `native-tls`.
    pub async fn connect(endpoint: &Endpoint) -> Result<Self, TransportError> {
        Self::connect_with_stage(endpoint, |_| {}).await
    }

    /// Connects while reporting observable remote handshake stages (`Dialing`,
    /// `Authenticating`, `Syncing`) and enabling `TCP_NODELAY` on remote sockets.
    pub async fn connect_with_stage<F>(
        endpoint: &Endpoint,
        mut on_stage: F,
    ) -> Result<Self, TransportError>
    where
        F: FnMut(RemoteConnectStage),
    {
        match endpoint {
            Endpoint::Local { state_dir } => connect_local(state_dir).await,
            Endpoint::Remote { url, password } => {
                connect_remote_with_stage(url, password, &mut on_stage).await
            }
        }
    }

    /// Connects with exponential backoff retries per `policy`.
    pub async fn connect_with_backoff(
        endpoint: &Endpoint,
        policy: ReconnectPolicy,
    ) -> Result<Self, TransportError> {
        let mut attempt = 0u32;
        loop {
            match Self::connect(endpoint).await {
                Ok(t) => return Ok(t),
                Err(e) => {
                    attempt = attempt.saturating_add(1);
                    if let Some(max) = policy.max_attempts
                        && attempt >= max
                    {
                        return Err(TransportError::ReconnectExhausted(e.to_string()));
                    }
                    tokio::time::sleep(policy.delay_for_attempt(attempt.saturating_sub(1))).await;
                }
            }
        }
    }

    #[cfg(unix)]
    pub fn from_unix_stream(stream: tokio::net::UnixStream) -> Self {
        Self {
            inner: InnerTransport::Unix(stream),
        }
    }

    pub fn is_remote(&self) -> bool {
        matches!(self.inner, InnerTransport::WebSocket(_))
    }

    /// Splits this transport into independent async sender and receiver halves.
    pub fn split(self) -> (TransportSender, TransportReceiver) {
        match self.inner {
            #[cfg(unix)]
            InnerTransport::Unix(stream) => {
                let (read, write) = stream.into_split();
                (
                    TransportSender {
                        inner: SenderInner::Unix(write),
                    },
                    TransportReceiver {
                        inner: ReceiverInner::Unix(read),
                        pending: VecDeque::new(),
                    },
                )
            }
            #[cfg(windows)]
            InnerTransport::NamedPipe(pipe) => {
                let (read, write) = tokio::io::split(pipe);
                (
                    TransportSender {
                        inner: SenderInner::NamedPipe(write),
                    },
                    TransportReceiver {
                        inner: ReceiverInner::NamedPipe(read),
                        pending: VecDeque::new(),
                    },
                )
            }
            InnerTransport::WebSocket(ws) => {
                let (sink, stream) = (*ws).split();
                (
                    TransportSender {
                        inner: SenderInner::WebSocket(Box::new(sink)),
                    },
                    TransportReceiver {
                        inner: ReceiverInner::WebSocket(Box::new(stream)),
                        pending: VecDeque::new(),
                    },
                )
            }
        }
    }
}

enum SenderInner {
    #[cfg(unix)]
    Unix(tokio::net::unix::OwnedWriteHalf),
    #[cfg(windows)]
    NamedPipe(tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeClient>),
    WebSocket(Box<SplitSink<WsStream, Message>>),
}

pub struct TransportSender {
    inner: SenderInner,
}

impl TransportSender {
    pub async fn send(&mut self, frame: &WireFrame) -> Result<(), TransportError> {
        match &mut self.inner {
            #[cfg(unix)]
            SenderInner::Unix(writer) => {
                write_ipc_frame(writer, frame).await?;
                Ok(())
            }
            #[cfg(windows)]
            SenderInner::NamedPipe(writer) => {
                write_ipc_frame(writer, frame).await?;
                Ok(())
            }
            SenderInner::WebSocket(sink) => {
                let payload = try_encode_frame(frame)?;
                sink.send(Message::Binary(payload))
                    .await
                    .map_err(|e| TransportError::WebSocket(e.to_string()))?;
                Ok(())
            }
        }
    }

    /// Sends one or more `WireFrame`s, coalescing into compressed/batched wire packets
    /// (`encode_wire_packet`) when `allow_compression` is enabled on a WebSocket transport,
    /// or feeding and flushing in a single flush otherwise.
    pub async fn send_batch(
        &mut self,
        frames: &[WireFrame],
        allow_compression: bool,
    ) -> Result<(), TransportError> {
        if frames.is_empty() {
            return Ok(());
        }
        match &mut self.inner {
            #[cfg(unix)]
            SenderInner::Unix(writer) => {
                for frame in frames {
                    write_ipc_frame(writer, frame).await?;
                }
                Ok(())
            }
            #[cfg(windows)]
            SenderInner::NamedPipe(writer) => {
                for frame in frames {
                    write_ipc_frame(writer, frame).await?;
                }
                Ok(())
            }
            SenderInner::WebSocket(sink) => {
                if allow_compression {
                    for chunk in frames.chunks(MAX_WIRE_BATCH_FRAMES) {
                        let payload = encode_wire_packet(chunk, true)?;
                        sink.feed(Message::Binary(payload))
                            .await
                            .map_err(|e| TransportError::WebSocket(e.to_string()))?;
                    }
                    sink.flush()
                        .await
                        .map_err(|e| TransportError::WebSocket(e.to_string()))?;
                } else if frames.len() == 1 {
                    let payload = try_encode_frame(&frames[0])?;
                    sink.send(Message::Binary(payload))
                        .await
                        .map_err(|e| TransportError::WebSocket(e.to_string()))?;
                } else {
                    for frame in frames {
                        let payload = try_encode_frame(frame)?;
                        sink.feed(Message::Binary(payload))
                            .await
                            .map_err(|e| TransportError::WebSocket(e.to_string()))?;
                    }
                    sink.flush()
                        .await
                        .map_err(|e| TransportError::WebSocket(e.to_string()))?;
                }
                Ok(())
            }
        }
    }

    pub async fn close(&mut self) -> Result<(), TransportError> {
        match &mut self.inner {
            #[cfg(unix)]
            SenderInner::Unix(writer) => {
                use tokio::io::AsyncWriteExt;
                let _ = writer.shutdown().await;
                Ok(())
            }
            #[cfg(windows)]
            SenderInner::NamedPipe(writer) => {
                use tokio::io::AsyncWriteExt;
                let _ = writer.shutdown().await;
                Ok(())
            }
            SenderInner::WebSocket(sink) => {
                let _ = sink.send(Message::Close(None)).await;
                let _ = sink.close().await;
                Ok(())
            }
        }
    }
}

enum ReceiverInner {
    #[cfg(unix)]
    Unix(tokio::net::unix::OwnedReadHalf),
    #[cfg(windows)]
    NamedPipe(tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeClient>),
    WebSocket(Box<SplitStream<WsStream>>),
}

pub struct TransportReceiver {
    inner: ReceiverInner,
    pending: VecDeque<WireFrame>,
}

impl TransportReceiver {
    /// Reads the next decoded `WireFrame`, returning `Ok(None)` on clean EOF / close.
    pub async fn recv(&mut self) -> Result<Option<WireFrame>, TransportError> {
        if let Some(frame) = self.pending.pop_front() {
            return Ok(Some(frame));
        }
        let mut batch = self.recv_batch().await?;
        if batch.is_empty() {
            return Ok(None);
        }
        let first = batch.remove(0);
        self.pending.extend(batch);
        Ok(Some(first))
    }

    /// Reads the next packet (decoding `0x80` Deflate and `0x81` frame batches on WebSocket).
    ///
    /// Returns `Ok(Vec::new())` on clean EOF / untagged Close, or
    /// `Err(TransportError::RemoteClosed { code, reason })` when the peer sends a WebSocket
    /// `CloseFrame` with an explicit status code (such as `1008 Policy` revocation or `1001 Away`).
    pub async fn recv_batch(&mut self) -> Result<Vec<WireFrame>, TransportError> {
        if !self.pending.is_empty() {
            return Ok(self.pending.drain(..).collect());
        }
        match &mut self.inner {
            #[cfg(unix)]
            ReceiverInner::Unix(reader) => Ok(read_ipc_frame(reader).await?.into_iter().collect()),
            #[cfg(windows)]
            ReceiverInner::NamedPipe(reader) => {
                Ok(read_ipc_frame(reader).await?.into_iter().collect())
            }
            ReceiverInner::WebSocket(stream) => loop {
                match stream.next().await {
                    None => return Ok(Vec::new()),
                    Some(Ok(Message::Binary(data))) => {
                        return Ok(decode_wire_packet(&data)?);
                    }
                    Some(Ok(Message::Close(Some(cf)))) => {
                        return Err(TransportError::RemoteClosed {
                            code: Some(u16::from(cf.code)),
                            reason: cf.reason.to_string(),
                        });
                    }
                    Some(Ok(Message::Close(None))) => return Ok(Vec::new()),
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
                    Some(Ok(Message::Text(_))) => {
                        return Err(TransportError::WebSocket(
                            "unexpected text frame on binary dorat websocket".to_string(),
                        ));
                    }
                    Some(Err(e)) => return Err(TransportError::WebSocket(e.to_string())),
                }
            },
        }
    }
}

/// Computes the HTTP `Origin` header for remote WebSocket upgrades.
///
/// Attached strictly for TLS (`https://` / `wss://`) endpoints so native
/// `dorat --remote-host` connections satisfy strict Cloudflare Tunnel `Origin`
/// validation (`https://<hostname>`), while leaving non-TLS local TCP behavior unchanged.
pub fn remote_ws_origin_header(url: &NormalizedRemoteUrl) -> Option<String> {
    if !url.is_tls {
        return None;
    }
    let trimmed = url.http_base.trim().trim_end_matches('/');
    let (scheme, rest) = trimmed.split_once("://")?;
    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

fn build_remote_ws_request(
    url: &NormalizedRemoteUrl,
    password: &str,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, TransportError> {
    let mut req = url
        .ws_url
        .as_str()
        .into_client_request()
        .map_err(|e| TransportError::InvalidRequest(e.to_string()))?;

    let header_name = HeaderName::from_bytes(REMOTE_PASSWORD_HEADER.as_bytes())
        .map_err(|e| TransportError::InvalidRequest(e.to_string()))?;
    let header_value = HeaderValue::from_str(password).map_err(|_| {
        TransportError::InvalidRequest("invalid characters in remote password header".to_string())
    })?;
    req.headers_mut().insert(header_name, header_value);

    if let Some(origin) = remote_ws_origin_header(url) {
        let origin_value = HeaderValue::from_str(&origin)
            .map_err(|e| TransportError::InvalidRequest(e.to_string()))?;
        req.headers_mut().insert(ORIGIN, origin_value);
    }

    Ok(req)
}

fn sanitize_error_detail(raw: &str, secret: &str) -> String {
    let mut cleaned = dorat_core::security::strip_url_fragment(raw).to_string();
    if !secret.is_empty() && cleaned.contains(secret) {
        cleaned = cleaned.replace(secret, "[REDACTED]");
    }
    cleaned
}

fn map_ws_handshake_error(err: WsError, password: &str) -> TransportError {
    match err {
        WsError::Http(resp) => {
            let status = resp.status().as_u16();
            let detail = resp
                .status()
                .canonical_reason()
                .unwrap_or("HTTP error")
                .to_string();
            TransportError::HttpStatus { status, detail }
        }
        WsError::Tls(tls) => TransportError::Tls(sanitize_error_detail(&tls.to_string(), password)),
        WsError::Io(io) => TransportError::Io(io),
        other => TransportError::WebSocket(sanitize_error_detail(&other.to_string(), password)),
    }
}

async fn connect_remote_with_stage<F>(
    url: &NormalizedRemoteUrl,
    password: &str,
    on_stage: &mut F,
) -> Result<ClientTransport, TransportError>
where
    F: FnMut(RemoteConnectStage),
{
    let req = build_remote_ws_request(url, password)?;
    let host = req
        .uri()
        .host()
        .ok_or_else(|| TransportError::InvalidRequest("missing remote host".to_string()))?
        .to_string();
    let port = req
        .uri()
        .port_u16()
        .unwrap_or(if url.is_tls { 443 } else { 80 });
    let addr = format!("{host}:{port}");

    on_stage(RemoteConnectStage::Dialing);
    let socket = TcpStream::connect(&addr).await?;
    let _ = socket.set_nodelay(true);

    on_stage(RemoteConnectStage::Authenticating);
    let connector = if url.is_tls {
        let tls =
            native_tls::TlsConnector::new().map_err(|e| TransportError::Tls(e.to_string()))?;
        Some(Connector::NativeTls(tls))
    } else {
        Some(Connector::Plain)
    };

    let ws_cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME_LEN))
        .max_frame_size(Some(MAX_FRAME_LEN));

    let (ws_stream, _response) =
        client_async_tls_with_config(req, socket, Some(ws_cfg), connector)
            .await
            .map_err(|e| map_ws_handshake_error(e, password))?;

    on_stage(RemoteConnectStage::Syncing);
    Ok(ClientTransport {
        inner: InnerTransport::WebSocket(Box::new(ws_stream)),
    })
}

#[cfg(unix)]
async fn connect_local(state_dir: &std::path::Path) -> Result<ClientTransport, TransportError> {
    let sock_path = local_ipc_endpoint(state_dir);
    let stream = tokio::net::UnixStream::connect(&sock_path).await?;
    Ok(ClientTransport {
        inner: InnerTransport::Unix(stream),
    })
}

#[cfg(windows)]
async fn connect_local(state_dir: &std::path::Path) -> Result<ClientTransport, TransportError> {
    use std::os::windows::io::AsRawHandle;
    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;
    let pipe_path = local_ipc_endpoint(state_dir);
    let mut attempts = 0u32;

    let client = loop {
        match ClientOptions::new().open(&pipe_path) {
            Ok(c) => break c,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 20 => {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => return Err(TransportError::Io(e)),
        }
    };

    verify_named_pipe_server_same_user(client.as_raw_handle())?;

    Ok(ClientTransport {
        inner: InnerTransport::NamedPipe(client),
    })
}

#[cfg(windows)]
fn verify_named_pipe_server_same_user(raw_pipe_handle: *mut std::ffi::c_void) -> Result<(), TransportError> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn read_token_user_buf(token: HANDLE) -> Result<Vec<u8>, TransportError> {
        let mut needed: u32 = 0;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return Err(TransportError::ServerIdentityMismatch(
                "failed to query token user buffer length".to_string(),
            ));
        }
        let mut buf = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .map_err(|e| {
            TransportError::ServerIdentityMismatch(format!("GetTokenInformation failed: {e}"))
        })?;
        Ok(buf)
    }

    unsafe {
        let mut server_pid: u32 = 0;
        GetNamedPipeServerProcessId(HANDLE(raw_pipe_handle), &mut server_pid).map_err(|e| {
            TransportError::ServerIdentityMismatch(format!(
                "GetNamedPipeServerProcessId failed: {e}"
            ))
        })?;

        let server_proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid)
            .map_err(|e| {
                TransportError::ServerIdentityMismatch(format!(
                    "OpenProcess({server_pid}) failed: {e}"
                ))
            })?;
        let server_proc = OwnedHandle(server_proc);

        let mut server_token_raw = HANDLE::default();
        OpenProcessToken(server_proc.0, TOKEN_QUERY, &mut server_token_raw).map_err(|e| {
            TransportError::ServerIdentityMismatch(format!(
                "OpenProcessToken(server) failed: {e}"
            ))
        })?;
        let server_token = OwnedHandle(server_token_raw);

        let mut self_token_raw = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut self_token_raw).map_err(|e| {
            TransportError::ServerIdentityMismatch(format!(
                "OpenProcessToken(current) failed: {e}"
            ))
        })?;
        let self_token = OwnedHandle(self_token_raw);

        let server_buf = read_token_user_buf(server_token.0)?;
        let self_buf = read_token_user_buf(self_token.0)?;

        let server_sid = (*(server_buf.as_ptr() as *const TOKEN_USER)).User.Sid;
        let self_sid = (*(self_buf.as_ptr() as *const TOKEN_USER)).User.Sid;

        EqualSid(server_sid, self_sid).map_err(|_| {
            TransportError::ServerIdentityMismatch(format!(
                "named pipe server PID {server_pid} does not run under current user SID"
            ))
        })?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dorat_core::security::normalize_remote_host;

    #[test]
    fn test_build_remote_ws_request_attaches_origin_only_for_tls() {
        let tls_url = normalize_remote_host("https://demo-tunnel.trycloudflare.com/", false)
            .expect("valid https url");
        let req = build_remote_ws_request(&tls_url, "super-secret-password").expect("ws req");
        assert_eq!(
            req.headers().get(ORIGIN).and_then(|v| v.to_str().ok()),
            Some("https://demo-tunnel.trycloudflare.com")
        );
        assert_eq!(
            req.headers()
                .get(REMOTE_PASSWORD_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("super-secret-password")
        );

        let tls_subpath =
            normalize_remote_host("https://example.com:8443/dorat/ws", false).expect("subpath");
        let req_sub = build_remote_ws_request(&tls_subpath, "super-secret-password").unwrap();
        assert_eq!(
            req_sub.headers().get(ORIGIN).and_then(|v| v.to_str().ok()),
            Some("https://example.com:8443")
        );

        let local_plain =
            normalize_remote_host("http://127.0.0.1:7681", false).expect("valid local http");
        let req_plain = build_remote_ws_request(&local_plain, "super-secret-password").unwrap();
        assert!(
            req_plain.headers().get(ORIGIN).is_none(),
            "non-TLS local connections must not attach an Origin header"
        );
    }
}
