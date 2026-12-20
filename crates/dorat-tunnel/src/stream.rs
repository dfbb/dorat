//! QUIC `DataStream` accept loop and in-process HTTP / WebSocket origin bridge.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::capnp_wire::{
    ConnectRequest, ConnectResponse, ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE,
    HTTP_HEADER_PREFIX, HTTP_HOST_KEY, HTTP_METHOD_KEY, HTTP_STATUS_KEY, PROTOCOL_V1,
    RPC_STREAM_PROTOCOL_SIGNATURE, decode_connect_request, encode_connect_response,
    read_framed_message,
};
use crate::error::TunnelError;
use crate::quic::{QuicBidiStream, QuicConnection};

/// Maximum concurrent edge-initiated data streams handled simultaneously.
pub const MAX_CONCURRENT_STREAMS: usize = 256;
/// Maximum allowed `ConnectRequest` Cap'n Proto frame size (256 KiB).
pub const MAX_CONNECT_REQUEST_BYTES: usize = 256 * 1024;
/// Maximum HTTP request body size for general tunnel HTTP requests (64 KiB).
pub const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
/// Maximum HTTP request body size for `/_remote/login` (4 KiB).
pub const MAX_LOGIN_BODY_BYTES: usize = 4 * 1024;
/// Maximum unread request body bytes drained after sending an HTTP response (256 KiB).
const UNREAD_DRAIN_MAX_BYTES: usize = 256 * 1024;
/// Maximum time spent draining unread request body bytes (5s).
const UNREAD_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for reading the 6B signature + 2B version + `ConnectRequest` preamble.
const STREAM_PREAMBLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for reading bounded HTTP request bodies.
const HTTP_BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Decoded HTTP request delivered over a Cloudflare QUIC `DataStream`.
#[derive(Debug, Clone)]
pub struct TunnelHttpRequest {
    /// Active public Quick Tunnel hostname (e.g. `demo.trycloudflare.com`), for strict
    /// Origin enforcement inside `dorat-server`.
    pub public_hostname: String,
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// HTTP response returned by `TunnelOrigin` for `ConnectionType::Http` or rejected WS upgrades.
#[derive(Debug, Clone)]
pub struct TunnelHttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl TunnelHttpResponse {
    pub fn new(status: StatusCode, headers: HeaderMap, body: Bytes) -> Self {
        Self {
            status,
            headers,
            body,
        }
    }
}

/// Decoded WebSocket upgrade request delivered over a Cloudflare QUIC `DataStream`
/// (`ConnectionType::Websocket`). Note that Cloudflare Edge strips hop-by-hop
/// `Connection` and `Upgrade` headers.
#[derive(Debug, Clone)]
pub struct TunnelWsRequest {
    pub public_hostname: String,
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
}

/// Upgrade handler future invoked with the raw bidirectional QUIC stream AFTER the
/// `101 Switching Protocols` `ConnectResponse` preamble has been written and flushed.
pub type TunnelWsUpgradeFn =
    Box<dyn FnOnce(QuicBidiStream) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// Decision returned by `TunnelOrigin::handle_websocket`.
pub enum TunnelWsDecision {
    /// Reject the WebSocket upgrade with a standard HTTP error response (e.g. 400/401/403/429).
    Reject(TunnelHttpResponse),
    /// Accept the WebSocket upgrade: `dorat-tunnel` writes & flushes the `101` `ConnectResponse`
    /// preamble first, then hands the live `QuicBidiStream` to `on_upgraded`.
    Accept {
        response: TunnelHttpResponse,
        on_upgraded: TunnelWsUpgradeFn,
    },
}

/// Bidirectional async byte stream for in-process HTTP/1.1 + WebSocket tunnel bridging.
pub trait TunnelBiStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> TunnelBiStream for T {}

/// Boxed bidirectional tunnel stream handed to [`TunnelOrigin::serve_http1_stream`].
pub type TunnelIoStream = Box<dyn TunnelBiStream>;

/// In-process origin handler seam implemented by `dorat-server`.
pub trait TunnelOrigin: Send + Sync + 'static {
    fn handle_http(
        &self,
        req: TunnelHttpRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelHttpResponse> + Send>>;

    fn handle_websocket(
        &self,
        req: TunnelWsRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelWsDecision> + Send>>;

    /// Serves a raw HTTP/1.1 + WebSocket stream delivered over a reverse SSH tunnel channel.
    fn serve_http1_stream(
        &self,
        _public_hostname: String,
        _stream: TunnelIoStream,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async {})
    }
}

/// Runs the `accept_bi()` serving loop for an established, registered QUIC connection
/// until either `shutdown_rx` signals `true` or the connection closes.
pub(crate) async fn serve_data_streams(
    connection: &QuicConnection,
    public_hostname: String,
    origin: Arc<dyn TunnelOrigin>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), TunnelError> {
    let mut tasks: JoinSet<()> = JoinSet::new();

    let loop_result = loop {
        if *shutdown_rx.borrow() {
            break Ok(());
        }

        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break Ok(());
                }
            }
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(err) = joined {
                    tracing::debug!(error = %err, "tunnel data stream task panicked or aborted");
                }
            }
            accepted = connection.accept_bi(), if tasks.len() < MAX_CONCURRENT_STREAMS => {
                match accepted {
                    Ok(Some(stream)) => {
                        let origin = Arc::clone(&origin);
                        let host = public_hostname.clone();
                        tasks.spawn(async move {
                            handle_edge_stream(stream, host, origin).await;
                        });
                    }
                    Ok(None) => {
                        let reason = connection
                            .close_reason()
                            .unwrap_or_else(|| "QUIC connection closed by edge".to_string());
                        break Err(TunnelError::QuicConnection(reason));
                    }
                    Err(err) => break Err(err),
                }
            }
            close_err = connection.closed(), if tasks.len() >= MAX_CONCURRENT_STREAMS => {
                break Err(TunnelError::QuicConnection(close_err.to_string()));
            }
        }
    };

    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    loop_result
}

async fn handle_edge_stream(
    mut stream: QuicBidiStream,
    public_hostname: String,
    origin: Arc<dyn TunnelOrigin>,
) {
    let stream_id = stream.id();

    let mut sig = [0u8; 6];
    match tokio::time::timeout(STREAM_PREAMBLE_TIMEOUT, stream.read_exact(&mut sig)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            tracing::debug!(stream_id, error = %e, "failed to read stream signature");
            stream.reset_write();
            stream.stop_read();
            return;
        }
        Err(_) => {
            tracing::debug!(stream_id, "timed out reading stream signature");
            stream.reset_write();
            stream.stop_read();
            return;
        }
    }

    if sig == RPC_STREAM_PROTOCOL_SIGNATURE {
        tracing::debug!(
            stream_id,
            "closing edge-initiated RPC stream (not used by Quick Tunnel)"
        );
        stream.reset_write();
        stream.stop_read();
        return;
    }

    if sig != DATA_STREAM_PROTOCOL_SIGNATURE {
        tracing::debug!(stream_id, ?sig, "resetting stream with unknown protocol signature");
        stream.reset_write();
        stream.stop_read();
        return;
    }

    let mut version = [0u8; 2];
    match tokio::time::timeout(STREAM_PREAMBLE_TIMEOUT, stream.read_exact(&mut version)).await {
        Ok(Ok(_)) if &version == PROTOCOL_V1 => {}
        Ok(Ok(_)) => {
            tracing::debug!(stream_id, ?version, "unsupported data stream protocol version");
            stream.reset_write();
            stream.stop_read();
            return;
        }
        Ok(Err(e)) => {
            tracing::debug!(stream_id, error = %e, "failed to read stream protocol version");
            stream.reset_write();
            stream.stop_read();
            return;
        }
        Err(_) => {
            tracing::debug!(stream_id, "timed out reading stream protocol version");
            stream.reset_write();
            stream.stop_read();
            return;
        }
    }

    let frame = match tokio::time::timeout(
        STREAM_PREAMBLE_TIMEOUT,
        read_framed_message(&mut stream, MAX_CONNECT_REQUEST_BYTES),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(e)) => {
            tracing::debug!(stream_id, error = %e, "failed to read ConnectRequest frame");
            stream.reset_write();
            stream.stop_read();
            return;
        }
        Err(_) => {
            tracing::debug!(stream_id, "timed out reading ConnectRequest frame");
            stream.reset_write();
            stream.stop_read();
            return;
        }
    };

    let connect = match decode_connect_request(&frame) {
        Ok(req) => req,
        Err(e) => {
            tracing::debug!(stream_id, error = %e, "failed to decode ConnectRequest");
            stream.reset_write();
            stream.stop_read();
            return;
        }
    };

    match connect.connection_type {
        ConnectionType::Http => {
            handle_http_stream(stream, public_hostname, connect, origin).await;
        }
        ConnectionType::Websocket => {
            handle_websocket_stream(stream, public_hostname, connect, origin).await;
        }
        ConnectionType::Tcp => {
            handle_tcp_stream(stream).await;
        }
    }
}

async fn handle_http_stream(
    stream: QuicBidiStream,
    public_hostname: String,
    connect: ConnectRequest,
    origin: Arc<dyn TunnelOrigin>,
) {
    let (mut send, mut recv) = stream.split();

    let (method, uri, headers) = match parse_request_parts(&connect) {
        Ok(parts) => parts,
        Err(msg) => {
            let resp = ConnectResponse {
                error: msg,
                metadata: vec![(HTTP_STATUS_KEY.to_string(), "400".to_string())],
            };
            let _ = write_response_preamble(&mut send, &resp).await;
            let _ = send.finish();
            let _ = recv.stop(0u32.into());
            return;
        }
    };

    let body_limit = if uri.path() == "/_remote/login" {
        MAX_LOGIN_BODY_BYTES
    } else {
        MAX_HTTP_BODY_BYTES
    };

    let (body, eof_reached) = match read_http_request_body(&mut recv, &method, &headers, body_limit).await {
        Ok(pair) => pair,
        Err(BodyReadError::TooLarge) => {
            let mut resp_headers = HeaderMap::new();
            resp_headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            resp_headers.insert(
                HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            );
            let http_resp = TunnelHttpResponse::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                resp_headers,
                Bytes::from_static(br#"{"error":"payload_too_large"}"#),
            );
            let _ = write_http_response(&mut send, &http_resp).await;
            let _ = send.finish();
            drain_unread_request_body(recv).await;
            return;
        }
        Err(BodyReadError::InvalidContentLength) => {
            let mut resp_headers = HeaderMap::new();
            resp_headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            let http_resp = TunnelHttpResponse::new(
                StatusCode::BAD_REQUEST,
                resp_headers,
                Bytes::from_static(br#"{"error":"invalid_content_length"}"#),
            );
            let _ = write_http_response(&mut send, &http_resp).await;
            let _ = send.finish();
            let _ = recv.stop(0u32.into());
            return;
        }
        Err(BodyReadError::IoOrTimeout) => {
            let _ = send.reset(0u32.into());
            let _ = recv.stop(0u32.into());
            return;
        }
    };

    let req = TunnelHttpRequest {
        public_hostname,
        method,
        uri,
        headers,
        body,
    };
    let resp = origin.handle_http(req).await;

    if let Err(e) = write_http_response(&mut send, &resp).await {
        tracing::debug!(error = %e, "failed writing HTTP response over QUIC DataStream");
        let _ = send.reset(0u32.into());
        let _ = recv.stop(0u32.into());
        return;
    }

    let _ = send.finish();
    if !eof_reached {
        drain_unread_request_body(recv).await;
    }
}

async fn handle_websocket_stream(
    mut stream: QuicBidiStream,
    public_hostname: String,
    connect: ConnectRequest,
    origin: Arc<dyn TunnelOrigin>,
) {
    let (method, uri, headers) = match parse_request_parts(&connect) {
        Ok(parts) => parts,
        Err(msg) => {
            let resp = ConnectResponse {
                error: msg,
                metadata: vec![(HTTP_STATUS_KEY.to_string(), "400".to_string())],
            };
            let _ = write_response_preamble_bidi(&mut stream, &resp).await;
            stream.finish();
            stream.stop_read();
            return;
        }
    };

    let req = TunnelWsRequest {
        public_hostname,
        method,
        uri,
        headers,
    };

    match origin.handle_websocket(req).await {
        TunnelWsDecision::Reject(resp) => {
            let (mut send, recv) = stream.split();
            if write_http_response(&mut send, &resp).await.is_err() {
                let _ = send.reset(0u32.into());
            } else {
                let _ = send.finish();
            }
            drain_unread_request_body(recv).await;
        }
        TunnelWsDecision::Accept {
            response,
            on_upgraded,
        } => {
            let connect_resp = ConnectResponse {
                error: String::new(),
                metadata: encode_response_metadata(&response),
            };
            if let Err(e) = write_response_preamble_bidi(&mut stream, &connect_resp).await {
                tracing::debug!(error = %e, "failed writing WebSocket 101 preamble");
                stream.reset_write();
                stream.stop_read();
                return;
            }
            if let Err(e) = stream.flush().await {
                tracing::debug!(error = %e, "failed flushing WebSocket 101 preamble");
                stream.reset_write();
                stream.stop_read();
                return;
            }
            on_upgraded(stream).await;
        }
    }
}

async fn handle_tcp_stream(mut stream: QuicBidiStream) {
    let resp = ConnectResponse {
        error: "tcp tunneling not supported".to_string(),
        metadata: vec![(HTTP_STATUS_KEY.to_string(), "501".to_string())],
    };
    let _ = write_response_preamble_bidi(&mut stream, &resp).await;
    stream.finish();
    stream.stop_read();
}

enum BodyReadError {
    TooLarge,
    InvalidContentLength,
    IoOrTimeout,
}

async fn read_http_request_body(
    recv: &mut quinn::RecvStream,
    method: &Method,
    headers: &HeaderMap,
    limit: usize,
) -> Result<(Bytes, bool), BodyReadError> {
    if let Some(cl_val) = headers.get(header::CONTENT_LENGTH) {
        let cl_str = cl_val
            .to_str()
            .map_err(|_| BodyReadError::InvalidContentLength)?;
        let content_len: usize = cl_str
            .trim()
            .parse()
            .map_err(|_| BodyReadError::InvalidContentLength)?;
        if content_len > limit {
            return Err(BodyReadError::TooLarge);
        }
        if content_len == 0 {
            return Ok((Bytes::new(), false));
        }
        let mut buf = BytesMut::with_capacity(content_len);
        let mut chunk = [0u8; 4096];
        let mut eof = false;
        while buf.len() < content_len {
            let to_read = (content_len - buf.len()).min(chunk.len());
            let read_res =
                tokio::time::timeout(HTTP_BODY_READ_TIMEOUT, recv.read(&mut chunk[..to_read]))
                    .await
                    .map_err(|_| BodyReadError::IoOrTimeout)?;
            match read_res {
                Ok(Some(0)) | Ok(None) => {
                    eof = true;
                    break;
                }
                Ok(Some(n)) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => return Err(BodyReadError::IoOrTimeout),
            }
        }
        return Ok((buf.freeze(), eof));
    }

    let has_transfer_encoding = headers.contains_key(header::TRANSFER_ENCODING);
    if !has_transfer_encoding
        && matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE)
    {
        // Bodyless HTTP methods: avoid waiting for peer FIN before responding.
        return Ok((Bytes::new(), false));
    }

    let mut buf = BytesMut::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read_res = tokio::time::timeout(HTTP_BODY_READ_TIMEOUT, recv.read(&mut chunk))
            .await
            .map_err(|_| BodyReadError::IoOrTimeout)?;
        match read_res {
            Ok(None) | Ok(Some(0)) => return Ok((buf.freeze(), true)),
            Ok(Some(n)) => {
                if buf.len() + n > limit {
                    return Err(BodyReadError::TooLarge);
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(_) => return Err(BodyReadError::IoOrTimeout),
        }
    }
}

async fn drain_unread_request_body(mut recv: quinn::RecvStream) {
    let mut total = 0usize;
    let mut buf = [0u8; 8192];
    let deadline = tokio::time::Instant::now() + UNREAD_DRAIN_TIMEOUT;
    let mut reached_eof = false;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        match tokio::time::timeout(deadline - now, recv.read(&mut buf)).await {
            Ok(Ok(None)) | Ok(Ok(Some(0))) => {
                reached_eof = true;
                break;
            }
            Ok(Ok(Some(n))) => {
                total = total.saturating_add(n);
                if total >= UNREAD_DRAIN_MAX_BYTES {
                    break;
                }
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }

    if !reached_eof {
        let _ = recv.stop(0u32.into());
    }
}

fn parse_request_parts(connect: &ConnectRequest) -> Result<(Method, Uri, HeaderMap), String> {
    let mut method = Method::GET;
    let mut headers = HeaderMap::new();

    for (key, val) in &connect.metadata {
        if key == HTTP_METHOD_KEY {
            method = Method::from_bytes(val.as_bytes())
                .map_err(|e| format!("invalid HttpMethod: {e}"))?;
        } else if key == HTTP_HOST_KEY {
            if let Ok(hv) = HeaderValue::from_str(val) {
                headers.insert(header::HOST, hv);
            }
        } else if let Some(name) = key.strip_prefix(HTTP_HEADER_PREFIX)
            && let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(val),
            )
        {
            headers.append(hn, hv);
        }
    }

    let raw_uri = Uri::try_from(connect.dest.as_str())
        .map_err(|e| format!("invalid ConnectRequest dest URI: {e}"))?;
    let origin_form = match raw_uri.path_and_query() {
        Some(pq) => Uri::try_from(pq.as_str()).unwrap_or_else(|_| Uri::from_static("/")),
        None => Uri::from_static("/"),
    };

    Ok((method, origin_form, headers))
}

fn encode_response_metadata(resp: &TunnelHttpResponse) -> Vec<(String, String)> {
    let mut metadata = Vec::with_capacity(1 + resp.headers.len());
    metadata.push((
        HTTP_STATUS_KEY.to_string(),
        resp.status.as_u16().to_string(),
    ));
    for (name, val) in resp.headers.iter() {
        let text = match val.to_str() {
            Ok(s) => s.to_string(),
            Err(_) => String::from_utf8_lossy(val.as_bytes()).to_string(),
        };
        metadata.push((format!("{HTTP_HEADER_PREFIX}{name}"), text));
    }
    metadata
}

fn build_preamble_bytes(resp: &ConnectResponse) -> Vec<u8> {
    let capnp = encode_connect_response(resp);
    let mut out = Vec::with_capacity(DATA_STREAM_PROTOCOL_SIGNATURE.len() + PROTOCOL_V1.len() + capnp.len());
    out.extend_from_slice(&DATA_STREAM_PROTOCOL_SIGNATURE);
    out.extend_from_slice(PROTOCOL_V1);
    out.extend_from_slice(&capnp);
    out
}

async fn write_response_preamble(
    send: &mut quinn::SendStream,
    resp: &ConnectResponse,
) -> Result<(), TunnelError> {
    let preamble = build_preamble_bytes(resp);
    send.write_all(&preamble)
        .await
        .map_err(|e| TunnelError::QuicConnection(e.to_string()))?;
    Ok(())
}

async fn write_response_preamble_bidi(
    stream: &mut QuicBidiStream,
    resp: &ConnectResponse,
) -> Result<(), TunnelError> {
    let preamble = build_preamble_bytes(resp);
    stream.write_all(&preamble).await?;
    Ok(())
}

async fn write_http_response(
    send: &mut quinn::SendStream,
    resp: &TunnelHttpResponse,
) -> Result<(), TunnelError> {
    let connect_resp = ConnectResponse {
        error: String::new(),
        metadata: encode_response_metadata(resp),
    };
    write_response_preamble(send, &connect_resp).await?;
    if !resp.body.is_empty() {
        send.write_all(&resp.body)
            .await
            .map_err(|e| TunnelError::QuicConnection(e.to_string()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_request_parts_preserves_path_query_and_multi_headers() {
        let req = ConnectRequest {
            dest: "http://abc.trycloudflare.com/ws?session=1&v=2".to_string(),
            connection_type: ConnectionType::Websocket,
            metadata: vec![
                ("HttpMethod".into(), "GET".into()),
                ("HttpHost".into(), "abc.trycloudflare.com".into()),
                ("HttpHeader:cookie".into(), "a=1".into()),
                ("HttpHeader:cookie".into(), "b=2".into()),
                ("HttpHeader:sec-websocket-key".into(), "dGhlIHNhbXBsZSBub25jZQ==".into()),
            ],
        };
        let (method, uri, headers) = parse_request_parts(&req).unwrap();
        assert_eq!(method, Method::GET);
        assert_eq!(uri.to_string(), "/ws?session=1&v=2");
        assert_eq!(headers.get(header::HOST).unwrap(), "abc.trycloudflare.com");
        let cookies: Vec<&str> = headers
            .get_all(header::COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cookies, vec!["a=1", "b=2"]);
    }
}
