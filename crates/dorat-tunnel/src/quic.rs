//! QUIC + Rustls transport layer for Cloudflare Quick Tunnel (`quinn 0.11` + `rustls 0.23`).

use std::io::{self, Cursor};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::{Arc, Once};
use std::task::{Context, Poll};
use std::time::Duration;

use quinn::{Endpoint, EndpointConfig, IdleTimeout, TransportConfig, VarInt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::error::TunnelError;

/// Embedded Cloudflare Edge / Origin Root CA PEM bundle (Apache-2.0, from `cloudflared`).
pub const CLOUDFLARE_ORIGIN_CA_PEM: &[u8] = include_bytes!("../certs/cloudflare_origin_ca.pem");
/// TLS SNI required by Cloudflare QUIC edge nodes.
pub const EDGE_SNI: &str = "quic.cftunnel.com";
/// TLS ALPN required by Cloudflare QUIC edge nodes.
pub const EDGE_ALPN: &[u8] = b"argotunnel";

/// Default QUIC handshake timeout (10s).
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// QUIC max idle timeout tolerating cross-border jitter (15s).
pub const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
/// QUIC keepalive interval matching `cloudflared` (1s) for NAT keepalive and live RTT reads.
pub const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(1);
/// Initial QUIC RTT estimate tuned for cross-continent links (150ms).
pub const INITIAL_RTT: Duration = Duration::from_millis(150);
/// Initial QUIC packet size for IPv4 peers (WARP-safe MTU).
pub const INITIAL_MTU_V4: u16 = 1232;
/// Initial QUIC packet size for IPv6 peers (WARP-safe MTU).
pub const INITIAL_MTU_V6: u16 = 1252;
/// QUIC connection-level receive window tuned for high-BDP links (8 MiB).
pub const CONNECTION_RECEIVE_WINDOW: u32 = 8 * 1024 * 1024;
/// QUIC per-stream receive window tuned for high-BDP links (2 MiB).
pub const STREAM_RECEIVE_WINDOW: u32 = 2 * 1024 * 1024;
/// QUIC send window matching `CONNECTION_RECEIVE_WINDOW` (8 MiB).
pub const SEND_WINDOW: u64 = CONNECTION_RECEIVE_WINDOW as u64;
/// Maximum concurrent bidirectional streams accepted from edge.
pub const MAX_CONCURRENT_BIDI_STREAMS: u32 = 256;
/// Maximum concurrent unidirectional streams accepted from edge.
pub const MAX_CONCURRENT_UNI_STREAMS: u32 = 64;

/// Returns the workspace-pinned `ring` `CryptoProvider`.
///
/// `rustls 0.23.49` deprecates `ring::default_provider()` in favor of `aws-lc-rs`,
/// but workspace `Cargo.toml` intentionally pins `ring` only for minimal cross-platform builds.
#[allow(deprecated)]
pub fn ring_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Idempotently installs the `ring` crypto provider for `rustls`.
#[allow(deprecated)]
pub fn ensure_crypto_provider() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Builds the `rustls::RootCertStore` combining `webpki-roots`, the embedded Cloudflare
/// Origin CA certificates, and optional extra PEM CA certificates (used by hermetic tests;
/// certificate verification is NEVER bypassed).
pub fn build_root_cert_store(
    extra_ca_pem: Option<&[u8]>,
) -> Result<rustls::RootCertStore, TunnelError> {
    let mut store = rustls::RootCertStore::empty();
    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let cf_added = add_pem_certs(&mut store, CLOUDFLARE_ORIGIN_CA_PEM, "embedded Cloudflare CA")?;
    if cf_added == 0 {
        return Err(TunnelError::TlsConfig(
            "embedded Cloudflare CA bundle contained no certificates".to_string(),
        ));
    }

    if let Some(extra_pem) = extra_ca_pem {
        let extra_added = add_pem_certs(&mut store, extra_pem, "extra root CA")?;
        if extra_added == 0 {
            return Err(TunnelError::TlsConfig(
                "extra root CA PEM contained no valid certificates".to_string(),
            ));
        }
    }

    Ok(store)
}

fn add_pem_certs(
    store: &mut rustls::RootCertStore,
    pem_bytes: &[u8],
    label: &str,
) -> Result<usize, TunnelError> {
    let mut cursor = Cursor::new(pem_bytes);
    let mut added = 0usize;
    for cert_res in rustls_pemfile::certs(&mut cursor) {
        let cert = cert_res.map_err(|e| {
            TunnelError::TlsConfig(format!("failed to parse PEM certificate from {label}: {e}"))
        })?;
        store.add(cert).map_err(|e| {
            TunnelError::TlsConfig(format!("failed to add certificate from {label}: {e}"))
        })?;
        added += 1;
    }
    Ok(added)
}

/// Builds a `quinn::TransportConfig` tuned for high-BDP / cross-continent Cloudflare Quick Tunnels
/// using Quinn's built-in BBR congestion controller and safe MTU discovery.
pub fn build_transport_config(peer_is_ipv6: bool) -> TransportConfig {
    let mut cfg = TransportConfig::default();
    cfg.max_idle_timeout(Some(
        IdleTimeout::try_from(MAX_IDLE_TIMEOUT).expect("15s idle timeout fits VarInt"),
    ));
    cfg.keep_alive_interval(Some(KEEP_ALIVE_INTERVAL));
    cfg.initial_rtt(INITIAL_RTT);
    cfg.initial_mtu(if peer_is_ipv6 {
        INITIAL_MTU_V6
    } else {
        INITIAL_MTU_V4
    });
    cfg.mtu_discovery_config(Some(quinn::MtuDiscoveryConfig::default()));
    cfg.receive_window(VarInt::from_u32(CONNECTION_RECEIVE_WINDOW));
    cfg.stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW));
    cfg.send_window(SEND_WINDOW);
    cfg.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    cfg.max_concurrent_bidi_streams(VarInt::from_u32(MAX_CONCURRENT_BIDI_STREAMS));
    cfg.max_concurrent_uni_streams(VarInt::from_u32(MAX_CONCURRENT_UNI_STREAMS));
    cfg
}

/// Owned bidirectional QUIC stream implementing `tokio::io::AsyncRead + AsyncWrite + Unpin + Send + 'static`
/// with zero internal mutex contention.
pub struct QuicBidiStream {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

impl QuicBidiStream {
    pub fn new(send: quinn::SendStream, recv: quinn::RecvStream) -> Self {
        Self { send, recv }
    }

    /// Splits into owned `(SendStream, RecvStream)` halves.
    pub fn split(self) -> (quinn::SendStream, quinn::RecvStream) {
        (self.send, self.recv)
    }

    /// Returns the numeric QUIC stream ID for diagnostics.
    pub fn id(&self) -> u64 {
        u64::from(self.send.id())
    }

    /// Cleanly finishes the send half (`FIN`).
    pub fn finish(&mut self) {
        let _ = self.send.finish();
    }

    /// Cleanly finishes the send half (`FIN`) and awaits peer QUIC acknowledgement of all
    /// transmitted stream data before the caller closes the QUIC connection.
    pub async fn finish_and_wait_acked(&mut self) {
        let _ = self.send.finish();
        let _ = self.send.stopped().await;
    }

    /// Resets the send half (`RESET_STREAM(0)`).
    pub fn reset_write(&mut self) {
        let _ = self.send.reset(0u32.into());
    }

    /// Stops the receive half (`STOP_SENDING(0)`), releasing peer flow-control credits.
    pub fn stop_read(&mut self) {
        let _ = self.recv.stop(0u32.into());
    }
}

impl AsyncRead for QuicBidiStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        <quinn::RecvStream as AsyncRead>::poll_read(Pin::new(&mut self.get_mut().recv), cx, buf)
    }
}

impl AsyncWrite for QuicBidiStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        <quinn::SendStream as AsyncWrite>::poll_write(Pin::new(&mut self.get_mut().send), cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        <quinn::SendStream as AsyncWrite>::poll_flush(Pin::new(&mut self.get_mut().send), cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        <quinn::SendStream as AsyncWrite>::poll_shutdown(Pin::new(&mut self.get_mut().send), cx)
    }
}

/// Established QUIC connection to a Cloudflare Edge node.
pub struct QuicConnection {
    connection: quinn::Connection,
    endpoint: Endpoint,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
}

impl QuicConnection {
    /// Dials `peer` over QUIC with SNI `quic.cftunnel.com`, ALPN `argotunnel`, and 0-RTT disabled.
    pub async fn connect(
        peer: SocketAddr,
        extra_ca_pem: Option<&[u8]>,
        handshake_timeout: Duration,
    ) -> Result<Self, TunnelError> {
        ensure_crypto_provider();

        let root_store = build_root_cert_store(extra_ca_pem)?;
        let mut tls = rustls::ClientConfig::builder_with_provider(ring_crypto_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| TunnelError::TlsConfig(format!("invalid TLS protocol versions: {e}")))?
            .with_root_certificates(root_store)
            .with_no_client_auth();
        tls.alpn_protocols = vec![EDGE_ALPN.to_vec()];
        tls.enable_early_data = false;

        let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
            .map_err(|e| TunnelError::TlsConfig(format!("failed to build QUIC TLS config: {e}")))?;

        let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
        client_cfg.transport_config(Arc::new(build_transport_config(peer.is_ipv6())));

        let bind_addr: SocketAddr = if peer.is_ipv6() {
            "[::]:0".parse().expect("valid IPv6 bind addr")
        } else {
            "0.0.0.0:0".parse().expect("valid IPv4 bind addr")
        };
        let udp_socket = UdpSocket::bind(bind_addr)
            .map_err(|e| TunnelError::UdpBind(format!("bind {bind_addr} failed: {e}")))?;
        let local_addr = udp_socket
            .local_addr()
            .map_err(|e| TunnelError::UdpBind(format!("local_addr failed: {e}")))?;

        // Ensure aborted/failed handshake futures immediately close the QUIC endpoint
        // so Happy-Eyeballs racing never leaks orphan UDP sockets or EndpointDriver tasks.
        struct EndpointCloseGuard(Option<Endpoint>);
        impl Drop for EndpointCloseGuard {
            fn drop(&mut self) {
                if let Some(ep) = self.0.take() {
                    ep.close(0u32.into(), b"");
                }
            }
        }

        let endpoint = Endpoint::new(
            EndpointConfig::default(),
            None,
            udp_socket,
            Arc::new(quinn::TokioRuntime),
        )
        .map_err(|e| TunnelError::UdpBind(format!("failed to create QUIC endpoint: {e}")))?;
        let mut endpoint_guard = EndpointCloseGuard(Some(endpoint));

        let connecting = endpoint_guard
            .0
            .as_ref()
            .expect("endpoint present")
            .connect_with(client_cfg, peer, EDGE_SNI)
            .map_err(|e| TunnelError::QuicConnect(format!("QUIC connect init failed: {e}")))?;

        let connection = tokio::time::timeout(handshake_timeout, connecting)
            .await
            .map_err(|_| {
                TunnelError::QuicConnect(format!(
                    "QUIC handshake to {peer} timed out (UDP 7844 blocked?)"
                ))
            })?
            .map_err(|e| {
                TunnelError::QuicConnect(format!("QUIC handshake to {peer} failed: {e}"))
            })?;

        let endpoint = endpoint_guard.0.take().expect("endpoint present");
        Ok(Self {
            connection,
            endpoint,
            local_addr,
            peer_addr: peer,
        })
    }

    /// Opens the client-initiated control stream (Stream 0).
    pub async fn open_control_stream(&self) -> Result<QuicBidiStream, TunnelError> {
        let (send, recv) = self
            .connection
            .open_bi()
            .await
            .map_err(|e| TunnelError::QuicConnection(format!("open control stream failed: {e}")))?;
        Ok(QuicBidiStream::new(send, recv))
    }

    /// Accepts the next edge-initiated bidirectional stream, returning `Ok(None)` when
    /// the connection closes.
    pub async fn accept_bi(&self) -> Result<Option<QuicBidiStream>, TunnelError> {
        match self.connection.accept_bi().await {
            Ok((send, recv)) => Ok(Some(QuicBidiStream::new(send, recv))),
            Err(err) if is_connection_close(&err) => Ok(None),
            Err(err) => Err(TunnelError::QuicConnection(format!("accept_bi failed: {err}"))),
        }
    }

    /// Resolves when the underlying QUIC connection closes.
    pub async fn closed(&self) -> quinn::ConnectionError {
        self.connection.closed().await
    }

    /// Returns a cloned handle to the underlying `quinn::Connection` for zero-traffic
    /// live RTT inspection (`conn.rtt()`).
    pub fn inner_connection(&self) -> quinn::Connection {
        self.connection.clone()
    }

    /// Returns the current QUIC RTT estimate in milliseconds.
    pub fn rtt_ms(&self) -> u32 {
        u32::try_from(self.connection.rtt().as_millis()).unwrap_or(u32::MAX)
    }

    /// Returns the reason the connection closed, if already closed.
    pub fn close_reason(&self) -> Option<String> {
        self.connection.close_reason().map(|e| e.to_string())
    }

    /// Returns the bound local UDP IP as raw 4-byte IPv4 or 16-byte IPv6 bytes for `originLocalIp`.
    pub fn local_ip_bytes(&self) -> Vec<u8> {
        match self.local_addr.ip() {
            IpAddr::V4(v4) => v4.octets().to_vec(),
            IpAddr::V6(v6) => v6.octets().to_vec(),
        }
    }

    /// Returns the remote peer edge address.
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    /// Gracefully closes the QUIC connection with application error code `0`.
    pub fn close(&self) {
        self.connection.close(0u32.into(), b"");
    }
}

impl Drop for QuicConnection {
    fn drop(&mut self) {
        self.connection.close(0u32.into(), b"");
        self.endpoint.close(0u32.into(), b"");
    }
}

fn is_connection_close(err: &quinn::ConnectionError) -> bool {
    matches!(
        err,
        quinn::ConnectionError::LocallyClosed
            | quinn::ConnectionError::ApplicationClosed(_)
            | quinn::ConnectionError::ConnectionClosed(_)
            | quinn::ConnectionError::Reset
            | quinn::ConnectionError::TimedOut
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embedded_cloudflare_ca_bundle_loads_three_certs() {
        ensure_crypto_provider();
        let mut store = rustls::RootCertStore::empty();
        let count = add_pem_certs(&mut store, CLOUDFLARE_ORIGIN_CA_PEM, "cf").unwrap();
        assert_eq!(count, 3, "expected exactly 3 Apache-2.0 Cloudflare Edge CA certs");

        let full_store = build_root_cert_store(None).expect("full root cert store");
        assert!(full_store.len() >= 3);
    }

    #[test]
    fn test_build_root_cert_store_rejects_empty_extra_pem() {
        ensure_crypto_provider();
        let err = build_root_cert_store(Some(b"not a pem")).unwrap_err();
        assert!(err.is_fatal());
    }

    #[test]
    fn test_quic_bidi_stream_is_unpin_send_static() {
        fn assert_traits<T: AsyncRead + AsyncWrite + Unpin + Send + 'static>() {}
        assert_traits::<QuicBidiStream>();
    }

    #[test]
    fn test_build_transport_config_high_bdp_bbr() {
        assert_eq!(MAX_IDLE_TIMEOUT, Duration::from_secs(15));
        assert_eq!(KEEP_ALIVE_INTERVAL, Duration::from_secs(1));
        assert_eq!(INITIAL_RTT, Duration::from_millis(150));
        assert_eq!(CONNECTION_RECEIVE_WINDOW, 8 * 1024 * 1024);
        assert_eq!(STREAM_RECEIVE_WINDOW, 2 * 1024 * 1024);
        assert_eq!(SEND_WINDOW, 8 * 1024 * 1024);

        let cfg_v4 = format!("{:?}", build_transport_config(false));
        assert!(
            cfg_v4.contains("max_idle_timeout: Some(15000)"),
            "expected 15s idle timeout in {cfg_v4}"
        );
        assert!(
            cfg_v4.contains("keep_alive_interval: Some(1s)"),
            "expected 1s keepalive in {cfg_v4}"
        );
        assert!(
            cfg_v4.contains("receive_window: 8388608"),
            "expected 8 MiB receive_window in {cfg_v4}"
        );
        assert!(
            cfg_v4.contains("stream_receive_window: 2097152"),
            "expected 2 MiB stream_receive_window in {cfg_v4}"
        );
        assert!(
            cfg_v4.contains("send_window: 8388608"),
            "expected 8 MiB send_window in {cfg_v4}"
        );
        assert!(
            cfg_v4.contains("initial_rtt: 150ms"),
            "expected 150ms initial_rtt in {cfg_v4}"
        );
        assert!(
            cfg_v4.contains("initial_mtu: 1232"),
            "expected IPv4 WARP-safe initial_mtu in {cfg_v4}"
        );
        assert!(
            cfg_v4.contains("mtu_discovery_config: Some("),
            "expected MTU discovery enabled in {cfg_v4}"
        );

        let cfg_v6 = format!("{:?}", build_transport_config(true));
        assert!(
            cfg_v6.contains("initial_mtu: 1252"),
            "expected IPv6 WARP-safe initial_mtu in {cfg_v6}"
        );
        assert!(
            cfg_v6.contains("mtu_discovery_config: Some("),
            "expected MTU discovery enabled for IPv6 in {cfg_v6}"
        );
    }
}
