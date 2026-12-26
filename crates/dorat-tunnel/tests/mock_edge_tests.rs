//! Hermetic Mock QUIC Edge integration tests + `#[ignore]` live Cloudflare smoke test.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use dorat_core::protocol::{
    RemoteTunnelState, TunnelLogEntry, TunnelLogLevel, TunnelProvider, TunnelStage,
};
use dorat_tunnel::api::classify_provision_http_status;
use dorat_tunnel::capnp_wire::{
    ConnectRequest, ConnectResponse, ConnectionDetails, ConnectionError, ConnectionResponse,
    ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE, HTTP_HEADER_PREFIX, HTTP_HOST_KEY,
    HTTP_METHOD_KEY, HTTP_STATUS_KEY, METHOD_REGISTER_CONNECTION, METHOD_UNREGISTER_CONNECTION,
    PROTOCOL_V1, REGISTRATION_SERVER_INTERFACE_ID, RPC_STREAM_PROTOCOL_SIGNATURE, RpcMessage,
    decode_connect_response, decode_register_connection_params_from_call, decode_rpc_message,
    encode_bootstrap_return, encode_connect_request, encode_empty_return,
    encode_register_connection_return, read_framed_message, write_framed_message,
};
use dorat_tunnel::quic::{EDGE_ALPN, EDGE_SNI, ensure_crypto_provider, ring_crypto_provider};
use dorat_tunnel::rpc::{DEFAULT_CLOUDFLARED_FEATURES, MAX_RPC_FRAME_BYTES};
use dorat_tunnel::{
    QuickTunnelCredentials, SupervisorTimings, TunnelBackend, TunnelError, TunnelEvent,
    TunnelHttpRequest, TunnelHttpResponse, TunnelOrigin, TunnelWsDecision, TunnelWsRequest,
    spawn_quick_tunnel, spawn_quick_tunnel_with_backend,
};
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;

fn fast_timings() -> SupervisorTimings {
    SupervisorTimings {
        provision_backoff_base: Duration::from_millis(15),
        provision_429_min_backoff: Duration::from_millis(30),
        outage_probe_interval: Duration::from_secs(10),
        outage_retry_in_secs: 60,
        reconnect_backoff_base: Duration::from_millis(15),
        reconnect_max_backoff: Duration::from_millis(100),
        reprovision_cooldown: Duration::from_millis(20),
        graceful_unregister_timeout: Duration::from_secs(2),
        quic_handshake_timeout: Duration::from_secs(5),
        edge_race_concurrency: dorat_tunnel::supervisor::EDGE_RACE_CONCURRENCY,
        edge_race_stagger: dorat_tunnel::supervisor::EDGE_RACE_STAGGER,
        rpc_timeout: Duration::from_secs(5),
        max_reconnect_attempts: 3,
        max_provision_failures_before_error: 3,
        ..SupervisorTimings::default()
    }
}

struct MockCert {
    cert_pem: Vec<u8>,
    server_config: quinn::ServerConfig,
}

fn generate_mock_edge_cert() -> MockCert {
    ensure_crypto_provider();
    let certified =
        rcgen::generate_simple_self_signed(vec![EDGE_SNI.to_string()]).expect("rcgen cert");
    let cert_pem = certified.cert.pem().into_bytes();
    let cert_der = rustls::pki_types::CertificateDer::from(certified.cert.der().to_vec());
    let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()),
    );

    let mut tls = rustls::ServerConfig::builder_with_provider(ring_crypto_provider())
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .expect("server rustls config");
    tls.alpn_protocols = vec![EDGE_ALPN.to_vec()];

    let quic_server_crypto =
        quinn::crypto::rustls::QuicServerConfig::try_from(tls).expect("quinn server crypto");
    let server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_server_crypto));
    MockCert {
        cert_pem,
        server_config,
    }
}

fn bind_mock_edge_endpoint(server_config: quinn::ServerConfig) -> (quinn::Endpoint, SocketAddr) {
    let endpoint =
        quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).expect("server bind");
    let addr = endpoint.local_addr().expect("local addr");
    (endpoint, addr)
}

fn sample_creds(hostname: &str, id_byte: u8) -> QuickTunnelCredentials {
    QuickTunnelCredentials {
        tunnel_id: [id_byte; 16],
        account_tag: "mock-acct".to_string(),
        tunnel_secret: b"mock-secret-24-bytes-xyz".to_vec(),
        hostname: hostname.to_string(),
    }
}

struct TestOrigin;

impl TunnelOrigin for TestOrigin {
    fn handle_http(
        &self,
        req: TunnelHttpRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelHttpResponse> + Send>> {
        Box::pin(async move {
            let mut headers = HeaderMap::new();
            match req.uri.path() {
                "/index.html" | "/smoke" => {
                    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
                    headers.insert(
                        "x-public-host",
                        HeaderValue::from_str(&req.public_hostname).unwrap(),
                    );
                    TunnelHttpResponse::new(
                        StatusCode::OK,
                        headers,
                        Bytes::from_static(b"<h1>hello dorat</h1>"),
                    )
                }
                "/_remote/login" => {
                    headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    TunnelHttpResponse::new(StatusCode::OK, headers, req.body)
                }
                _ => TunnelHttpResponse::new(
                    StatusCode::NOT_FOUND,
                    headers,
                    Bytes::from_static(b"not found"),
                ),
            }
        })
    }

    fn handle_websocket(
        &self,
        req: TunnelWsRequest,
    ) -> Pin<Box<dyn Future<Output = TunnelWsDecision> + Send>> {
        Box::pin(async move {
            // Review Focus #3: Cloudflare Edge strips `Connection` and `Upgrade` headers,
            // so only `Sec-WebSocket-Version: 13`, `Sec-WebSocket-Key`, and strict `Origin`
            // are required.
            let version_ok = req
                .headers
                .get("sec-websocket-version")
                .and_then(|v| v.to_str().ok())
                == Some("13");
            let key = req
                .headers
                .get("sec-websocket-key")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let expected_origin = format!("https://{}", req.public_hostname);
            let expected_origin_443 = format!("https://{}:443", req.public_hostname);
            let origin_ok = req
                .headers
                .get(header::ORIGIN)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|o| {
                    o.eq_ignore_ascii_case(&expected_origin)
                        || o.eq_ignore_ascii_case(&expected_origin_443)
                });

            if !origin_ok {
                return TunnelWsDecision::Reject(TunnelHttpResponse::new(
                    StatusCode::FORBIDDEN,
                    HeaderMap::new(),
                    Bytes::from_static(b"forbidden origin"),
                ));
            }
            let Some(ws_key) = key.filter(|k| !k.is_empty() && version_ok) else {
                return TunnelWsDecision::Reject(TunnelHttpResponse::new(
                    StatusCode::BAD_REQUEST,
                    HeaderMap::new(),
                    Bytes::from_static(b"bad ws headers"),
                ));
            };

            let accept = derive_accept_key(ws_key.as_bytes());
            let mut headers = HeaderMap::new();
            headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
            headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
            headers.insert(
                "sec-websocket-accept",
                HeaderValue::from_str(&accept).unwrap(),
            );
            headers.insert(
                "x-content-type-options",
                HeaderValue::from_static("nosniff"),
            );

            let response = TunnelHttpResponse::new(
                StatusCode::SWITCHING_PROTOCOLS,
                headers,
                Bytes::new(),
            );

            TunnelWsDecision::Accept {
                response,
                on_upgraded: Box::new(move |stream| {
                    Box::pin(async move {
                        let mut ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
                        while let Some(Ok(msg)) = ws.next().await {
                            match msg {
                                Message::Text(txt) => {
                                    let _ = ws.send(Message::Text(format!("echo:{txt}").into())).await;
                                }
                                Message::Binary(bin) => {
                                    let _ = ws.send(Message::Binary(bin)).await;
                                }
                                Message::Ping(p) => {
                                    let _ = ws.send(Message::Pong(p)).await;
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }),
            }
        })
    }
}

struct EventCollector {
    states: Mutex<Vec<RemoteTunnelState>>,
    logs: Mutex<Vec<TunnelLogEntry>>,
    notify: Notify,
}

impl EventCollector {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            states: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
            notify: Notify::new(),
        })
    }

    fn callback(self: &Arc<Self>) -> Arc<dyn Fn(TunnelEvent) + Send + Sync> {
        let this = Arc::clone(self);
        Arc::new(move |ev| {
            match ev {
                TunnelEvent::StateChanged(st) => {
                    this.states.lock().unwrap().push(st);
                }
                TunnelEvent::Log(log) => {
                    this.logs.lock().unwrap().push(log);
                }
            }
            this.notify.notify_waiters();
        })
    }

    async fn wait_for_state(
        &self,
        timeout: Duration,
        mut pred: impl FnMut(&RemoteTunnelState) -> bool,
    ) -> RemoteTunnelState {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(found) = self.states.lock().unwrap().iter().find(|s| pred(s)).cloned() {
                return found;
            }
            let now = tokio::time::Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for state; observed states: {:?}",
                *self.states.lock().unwrap()
            );
            let _ = tokio::time::timeout(deadline - now, self.notify.notified()).await;
        }
    }

    fn states(&self) -> Vec<RemoteTunnelState> {
        self.states.lock().unwrap().clone()
    }

    fn logs(&self) -> Vec<TunnelLogEntry> {
        self.logs.lock().unwrap().clone()
    }
}

struct ScriptedBackend {
    provision_fn:
        Box<dyn Fn(usize) -> Result<QuickTunnelCredentials, TunnelError> + Send + Sync>,
    provision_calls: Arc<AtomicUsize>,
    edge_addrs: Vec<SocketAddr>,
    cert_pem: Vec<u8>,
    timings: SupervisorTimings,
}

impl TunnelBackend for ScriptedBackend {
    fn provision(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<QuickTunnelCredentials, TunnelError>> + Send>> {
        let idx = self.provision_calls.fetch_add(1, Ordering::SeqCst);
        let res = (self.provision_fn)(idx);
        Box::pin(async move { res })
    }

    fn discover_edge_addrs(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, TunnelError>> + Send>> {
        let addrs = self.edge_addrs.clone();
        Box::pin(async move { Ok(addrs) })
    }

    fn extra_root_certs_pem(&self) -> Option<Vec<u8>> {
        Some(self.cert_pem.clone())
    }

    fn timings(&self) -> SupervisorTimings {
        self.timings.clone()
    }
}

async fn read_data_stream_response(
    recv: &mut quinn::RecvStream,
) -> (ConnectResponse, Vec<u8>) {
    let mut sig = [0u8; 6];
    recv.read_exact(&mut sig).await.expect("resp sig");
    assert_eq!(sig, DATA_STREAM_PROTOCOL_SIGNATURE);
    let mut ver = [0u8; 2];
    recv.read_exact(&mut ver).await.expect("resp ver");
    assert_eq!(&ver, PROTOCOL_V1);
    let frame = read_framed_message(recv, 256 * 1024)
        .await
        .expect("resp capnp frame");
    let resp = decode_connect_response(&frame).expect("decode ConnectResponse");
    let mut body = Vec::new();
    recv.read_to_end(1024 * 1024)
        .await
        .map(|b| body = b)
        .expect("read body");
    (resp, body)
}

async fn write_data_stream_request(
    send: &mut quinn::SendStream,
    req: &ConnectRequest,
    body: &[u8],
    finish: bool,
) {
    send.write_all(&DATA_STREAM_PROTOCOL_SIGNATURE).await.unwrap();
    send.write_all(PROTOCOL_V1).await.unwrap();
    let frame = encode_connect_request(req);
    write_framed_message(send, &frame).await.unwrap();
    if !body.is_empty() {
        send.write_all(body).await.unwrap();
    }
    if finish {
        send.finish().unwrap();
    }
}

async fn perform_mock_control_handshake(
    ctrl_send: &mut quinn::SendStream,
    ctrl_recv: &mut quinn::RecvStream,
    reg_response: ConnectionResponse,
) -> dorat_tunnel::capnp_wire::RegisterConnectionParams {
    // Bootstrap(q=0)
    let f0 = read_framed_message(ctrl_recv, MAX_RPC_FRAME_BYTES)
        .await
        .expect("bootstrap frame");
    assert_eq!(
        decode_rpc_message(&f0).unwrap(),
        RpcMessage::Bootstrap { question_id: 0 }
    );
    write_framed_message(ctrl_send, &encode_bootstrap_return(0, 0))
        .await
        .unwrap();
    let f1 = read_framed_message(ctrl_recv, MAX_RPC_FRAME_BYTES)
        .await
        .expect("finish(0) frame");
    assert_eq!(
        decode_rpc_message(&f1).unwrap(),
        RpcMessage::Finish {
            question_id: 0,
            release_result_caps: false,
        }
    );

    // Call(q=1, registerConnection)
    let f2 = read_framed_message(ctrl_recv, MAX_RPC_FRAME_BYTES)
        .await
        .expect("register call frame");
    match decode_rpc_message(&f2).unwrap() {
        RpcMessage::Call(call) => {
            assert_eq!(call.question_id, 1);
            assert_eq!(call.target_imported_cap, Some(0));
            assert_eq!(call.interface_id, REGISTRATION_SERVER_INTERFACE_ID);
            assert_eq!(call.method_id, METHOD_REGISTER_CONNECTION);
        }
        other => panic!("expected registerConnection call, got {other:?}"),
    }
    let params = decode_register_connection_params_from_call(&f2).unwrap();
    write_framed_message(
        ctrl_send,
        &encode_register_connection_return(1, &reg_response),
    )
    .await
    .unwrap();
    let f3 = read_framed_message(ctrl_recv, MAX_RPC_FRAME_BYTES)
        .await
        .expect("finish(1) frame");
    assert_eq!(
        decode_rpc_message(&f3).unwrap(),
        RpcMessage::Finish {
            question_id: 1,
            release_result_caps: false,
        }
    );
    params
}

#[tokio::test]
async fn test_mock_quic_edge_http_and_websocket_roundtrip() {
    let cert = generate_mock_edge_cert();
    let (server_endpoint, edge_addr) = bind_mock_edge_endpoint(cert.server_config);
    let provision_calls = Arc::new(AtomicUsize::new(0));
    let expected_creds = sample_creds("test.trycloudflare.com", 0x5A);

    let backend = Arc::new(ScriptedBackend {
        provision_fn: Box::new({
            let creds = expected_creds.clone();
            move |_| Ok(creds.clone())
        }),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![edge_addr],
        cert_pem: cert.cert_pem,
        timings: fast_timings(),
    });

    let collector = EventCollector::new();
    let (unregister_tx, mut unregister_rx) = mpsc::channel::<bool>(1);
    let (edge_done_tx, mut edge_done_rx) = mpsc::channel::<()>(1);

    let edge_task = tokio::spawn(async move {
        let incoming = server_endpoint.accept().await.expect("incoming conn");
        let conn = incoming.await.expect("server handshake");
        let (mut ctrl_send, mut ctrl_recv) = conn.accept_bi().await.expect("control stream 0");

        let params = perform_mock_control_handshake(
            &mut ctrl_send,
            &mut ctrl_recv,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![0xAB; 16],
                location_name: "SJC".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;

        assert_eq!(params.auth.account_tag, "mock-acct");
        assert_eq!(params.auth.tunnel_secret, b"mock-secret-24-bytes-xyz");
        assert_eq!(params.tunnel_id, [0x5A; 16]);
        assert_eq!(params.conn_index, 0);
        assert_eq!(
            params.options.client.features,
            DEFAULT_CLOUDFLARED_FEATURES
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        );

        // 1. HTTP GET DataStream
        {
            let (mut s, mut r) = conn.open_bi().await.unwrap();
            let req = ConnectRequest {
                dest: "http://test.trycloudflare.com/index.html".to_string(),
                connection_type: ConnectionType::Http,
                metadata: vec![
                    (HTTP_METHOD_KEY.into(), "GET".into()),
                    (HTTP_HOST_KEY.into(), "test.trycloudflare.com".into()),
                ],
            };
            write_data_stream_request(&mut s, &req, b"", true).await;
            let (resp, body) = read_data_stream_response(&mut r).await;
            assert!(resp.error.is_empty());
            assert!(resp.metadata.contains(&(HTTP_STATUS_KEY.into(), "200".into())));
            assert!(
                resp.metadata
                    .contains(&(format!("{HTTP_HEADER_PREFIX}content-type"), "text/html".into()))
            );
            assert!(resp.metadata.contains(&(
                format!("{HTTP_HEADER_PREFIX}x-public-host"),
                "test.trycloudflare.com".into()
            )));
            assert_eq!(body, b"<h1>hello dorat</h1>");
        }

        // 2. HTTP POST /_remote/login > 4 KiB cap returns 413 Payload Too Large
        {
            let (mut s, mut r) = conn.open_bi().await.unwrap();
            let oversized = vec![b'x'; 4097];
            let req = ConnectRequest {
                dest: "http://test.trycloudflare.com/_remote/login".to_string(),
                connection_type: ConnectionType::Http,
                metadata: vec![
                    (HTTP_METHOD_KEY.into(), "POST".into()),
                    (HTTP_HOST_KEY.into(), "test.trycloudflare.com".into()),
                ],
            };
            write_data_stream_request(&mut s, &req, &oversized, true).await;
            let (resp, _body) = read_data_stream_response(&mut r).await;
            assert!(resp.metadata.contains(&(HTTP_STATUS_KEY.into(), "413".into())));
        }

        // 3. WebSocket DataStream intentionally OMITTING `Connection` & `Upgrade` headers
        {
            let (mut s, mut r) = conn.open_bi().await.unwrap();
            let ws_key = "dGhlIHNhbXBsZSBub25jZQ==";
            let req = ConnectRequest {
                dest: "http://test.trycloudflare.com/ws".to_string(),
                connection_type: ConnectionType::Websocket,
                metadata: vec![
                    (HTTP_METHOD_KEY.into(), "GET".into()),
                    (HTTP_HOST_KEY.into(), "test.trycloudflare.com".into()),
                    (
                        format!("{HTTP_HEADER_PREFIX}origin"),
                        "https://test.trycloudflare.com".into(),
                    ),
                    (format!("{HTTP_HEADER_PREFIX}sec-websocket-version"), "13".into()),
                    (format!("{HTTP_HEADER_PREFIX}sec-websocket-key"), ws_key.into()),
                ],
            };
            write_data_stream_request(&mut s, &req, b"", false).await;

            // Read 6B + 2B + 101 ConnectResponse preamble BEFORE switching to raw WS frames!
            let mut sig = [0u8; 6];
            r.read_exact(&mut sig).await.unwrap();
            assert_eq!(sig, DATA_STREAM_PROTOCOL_SIGNATURE);
            let mut ver = [0u8; 2];
            r.read_exact(&mut ver).await.unwrap();
            assert_eq!(&ver, PROTOCOL_V1);
            let resp_frame = read_framed_message(&mut r, 64 * 1024).await.unwrap();
            let resp = decode_connect_response(&resp_frame).unwrap();
            assert!(resp.error.is_empty());
            assert!(resp.metadata.contains(&(HTTP_STATUS_KEY.into(), "101".into())));
            let expected_accept = derive_accept_key(ws_key.as_bytes());
            assert!(resp.metadata.contains(&(
                format!("{HTTP_HEADER_PREFIX}sec-websocket-accept"),
                expected_accept
            )));

            // Bidirectional RFC 6455 WebSocket frames directly over the QUIC stream!
            let bidi = dorat_tunnel::QuicBidiStream::new(s, r);
            let mut ws_client = WebSocketStream::from_raw_socket(bidi, Role::Client, None).await;
            ws_client
                .send(Message::Text("ping-over-quic".into()))
                .await
                .unwrap();
            let reply = ws_client.next().await.unwrap().unwrap();
            assert_eq!(reply, Message::Text("echo:ping-over-quic".into()));
            let _ = ws_client.close(None).await;
        }

        // 4. TCP DataStream -> 501 Not Implemented
        {
            let (mut s, mut r) = conn.open_bi().await.unwrap();
            let req = ConnectRequest {
                dest: "127.0.0.1:22".to_string(),
                connection_type: ConnectionType::Tcp,
                metadata: vec![],
            };
            write_data_stream_request(&mut s, &req, b"", true).await;
            let (resp, _body) = read_data_stream_response(&mut r).await;
            assert_eq!(resp.error, "tcp tunneling not supported");
            assert!(resp.metadata.contains(&(HTTP_STATUS_KEY.into(), "501".into())));
        }

        // 5. Edge-initiated RPC stream signature is reset cleanly without killing connection
        {
            let (mut s, _r) = conn.open_bi().await.unwrap();
            s.write_all(&RPC_STREAM_PROTOCOL_SIGNATURE).await.unwrap();
            let _ = s.finish();
        }

        let _ = edge_done_tx.send(()).await;

        // 6. Expect graceful unregisterConnection RPC on shutdown!
        let f_unreg = read_framed_message(&mut ctrl_recv, MAX_RPC_FRAME_BYTES)
            .await
            .expect("unregisterConnection call");
        match decode_rpc_message(&f_unreg).unwrap() {
            RpcMessage::Call(call) => {
                assert_eq!(call.question_id, 2);
                assert_eq!(call.interface_id, REGISTRATION_SERVER_INTERFACE_ID);
                assert_eq!(call.method_id, METHOD_UNREGISTER_CONNECTION);
            }
            other => panic!("expected unregisterConnection call, got {other:?}"),
        }
        write_framed_message(&mut ctrl_send, &encode_empty_return(2))
            .await
            .unwrap();
        let f_fin = read_framed_message(&mut ctrl_recv, MAX_RPC_FRAME_BYTES)
            .await
            .expect("finish(2)");
        assert_eq!(
            decode_rpc_message(&f_fin).unwrap(),
            RpcMessage::Finish {
                question_id: 2,
                release_result_caps: false,
            }
        );
        let f_rel = read_framed_message(&mut ctrl_recv, MAX_RPC_FRAME_BYTES)
            .await
            .expect("release(0, 1)");
        assert_eq!(
            decode_rpc_message(&f_rel).unwrap(),
            RpcMessage::Release {
                id: 0,
                reference_count: 1,
            }
        );
        let _ = unregister_tx.send(true).await;
    });

    let handle = spawn_quick_tunnel_with_backend(
        Arc::new(TestOrigin),
        backend,
        collector.callback(),
    );

    let connected = collector
        .wait_for_state(Duration::from_secs(5), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    match connected {
        RemoteTunnelState::Connected {
            provider,
            public_url,
            edge_colo,
            rtt_ms,
        } => {
            assert_eq!(provider, Some(TunnelProvider::Cloudflare));
            assert_eq!(public_url, "https://test.trycloudflare.com:443");
            assert_eq!(edge_colo.as_deref(), Some("SJC"));
            assert!(rtt_ms.is_some());
        }
        other => panic!("expected Connected, got {other:?}"),
    }
    assert!(handle.current_rtt_ms().is_some());

    // Verify exact progress sequence: 15% -> 40% -> 65% -> 85% -> Connected
    let states = collector.states();
    let connecting_stages: Vec<(TunnelStage, u8)> = states
        .iter()
        .filter_map(|s| match s {
            RemoteTunnelState::Connecting {
                stage,
                progress_pct,
                ..
            } => Some((*stage, *progress_pct)),
            _ => None,
        })
        .collect();
    assert_eq!(
        connecting_stages,
        vec![
            (TunnelStage::Provisioning, 15),
            (TunnelStage::DiscoveringEdge, 40),
            (TunnelStage::ConnectingQuic, 65),
            (TunnelStage::Registering, 85),
        ]
    );

    // Wait for mock edge data stream tests to finish, then trigger graceful shutdown.
    tokio::time::timeout(Duration::from_secs(5), edge_done_rx.recv())
        .await
        .expect("edge data tests finished");

    handle.shutdown().await;

    let got_unregister = tokio::time::timeout(Duration::from_secs(3), unregister_rx.recv())
        .await
        .expect("unregister received")
        .unwrap();
    assert!(got_unregister);
    edge_task.await.unwrap();
    assert_eq!(provision_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_supervisor_edupconn_rotates_without_reprovision() {
    let cert = generate_mock_edge_cert();
    let (ep1, addr1) = bind_mock_edge_endpoint(cert.server_config.clone());
    let (ep2, addr2) = bind_mock_edge_endpoint(cert.server_config);
    let provision_calls = Arc::new(AtomicUsize::new(0));

    let backend = Arc::new(ScriptedBackend {
        provision_fn: Box::new(|_| Ok(sample_creds("edup.trycloudflare.com", 0x11))),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![addr1, addr2],
        cert_pem: cert.cert_pem,
        timings: fast_timings(),
    });

    // Edge #1 returns EDUPCONN
    let edge1 = tokio::spawn(async move {
        let conn = ep1.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        let _ = perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::Error(ConnectionError {
                cause: "EDUPCONN".to_string(),
                retry_after_ns: 0,
                should_retry: false,
            }),
        )
        .await;
    });

    // Edge #2 succeeds with LAX
    let edge2 = tokio::spawn(async move {
        let conn = ep2.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        let _ = perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![0x22; 16],
                location_name: "LAX".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        // Wait for connection close on shutdown
        let _ = conn.closed().await;
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(5), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            edge_colo: Some(ref colo),
            ..
        } if colo == "LAX"
    ));
    assert_eq!(
        provision_calls.load(Ordering::SeqCst),
        1,
        "EDUPCONN must rotate edge IP without re-provisioning"
    );

    handle.shutdown().await;
    edge1.await.unwrap();
    edge2.await.unwrap();
}

#[tokio::test]
async fn test_supervisor_transient_drop_preserves_url_then_reprovisions_after_3_failures() {
    let cert = generate_mock_edge_cert();
    let (ep, edge_addr) = bind_mock_edge_endpoint(cert.server_config);
    let provision_calls = Arc::new(AtomicUsize::new(0));

    let backend = Arc::new(ScriptedBackend {
        provision_fn: Box::new(|idx| {
            if idx == 0 {
                Ok(sample_creds("first.trycloudflare.com", 0x01))
            } else {
                Ok(sample_creds("second.trycloudflare.com", 0x02))
            }
        }),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![edge_addr],
        cert_pem: cert.cert_pem,
        timings: fast_timings(),
    });

    let edge_task = tokio::spawn(async move {
        // Connection 1: succeed then drop abruptly
        let conn1 = ep.accept().await.unwrap().await.unwrap();
        let (mut s1, mut r1) = conn1.accept_bi().await.unwrap();
        let p1 = perform_mock_control_handshake(
            &mut s1,
            &mut r1,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![1; 16],
                location_name: "SJC".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        assert_eq!(p1.tunnel_id, [0x01; 16]);
        tokio::time::sleep(Duration::from_millis(40)).await;
        conn1.close(1u32.into(), b"simulated edge drop");

        // Next 3 connections: client retries SAME credentials ([0x01; 16]), server rejects with retryable error
        for attempt in 1..=3 {
            let conn = ep.accept().await.unwrap().await.unwrap();
            let (mut s, mut r) = conn.accept_bi().await.unwrap();
            let params = perform_mock_control_handshake(
                &mut s,
                &mut r,
                ConnectionResponse::Error(ConnectionError {
                    cause: format!("transient failure #{attempt}"),
                    retry_after_ns: 0,
                    should_retry: true,
                }),
            )
            .await;
            assert_eq!(
                params.tunnel_id, [0x01; 16],
                "reconnect attempt {attempt} must reuse original credentials"
            );
            assert_eq!(params.options.num_previous_attempts, attempt as u8);
        }

        // Connection 5: after 3 failures, supervisor re-provisions and presents new credentials ([0x02; 16])!
        let conn5 = ep.accept().await.unwrap().await.unwrap();
        let (mut s5, mut r5) = conn5.accept_bi().await.unwrap();
        let p5 = perform_mock_control_handshake(
            &mut s5,
            &mut r5,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![2; 16],
                location_name: "NRT".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        assert_eq!(p5.tunnel_id, [0x02; 16]);
        let _ = conn5.closed().await;
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    // Wait until connected with the re-provisioned second URL.
    let second_connected = collector
        .wait_for_state(Duration::from_secs(5), |s| {
            matches!(
                s,
                RemoteTunnelState::Connected { public_url, .. }
                if public_url == "https://second.trycloudflare.com:443"
            )
        })
        .await;
    assert!(matches!(
        second_connected,
        RemoteTunnelState::Connected {
            edge_colo: Some(ref colo),
            ..
        } if colo == "NRT"
    ));

    // Verify all 3 reconnect attempts preserved `https://first.trycloudflare.com:443`.
    let states = collector.states();
    for attempt in 1..=3u32 {
        assert!(
            states.iter().any(|s| matches!(
                s,
                RemoteTunnelState::Reconnecting {
                    public_url: Some(url),
                    attempt: a,
                    ..
                } if url == "https://first.trycloudflare.com:443" && *a == attempt
            )),
            "expected Reconnecting preserving first.trycloudflare.com:443 for attempt {attempt}; states: {states:?}"
        );
    }
    assert_eq!(provision_calls.load(Ordering::SeqCst), 2);

    handle.shutdown().await;
    edge_task.await.unwrap();
}

#[tokio::test]
async fn test_supervisor_fatal_403_parks_in_error_until_trigger_retry() {
    let cert = generate_mock_edge_cert();
    let (ep, edge_addr) = bind_mock_edge_endpoint(cert.server_config);
    let provision_calls = Arc::new(AtomicUsize::new(0));

    let backend = Arc::new(ScriptedBackend {
        provision_fn: Box::new(|idx| {
            if idx == 0 {
                Err(classify_provision_http_status(
                    StatusCode::FORBIDDEN,
                    None,
                    br#"{"success":false,"errors":[{"code":403,"message":"forbidden by policy"}]}"#,
                    std::time::SystemTime::now(),
                ))
            } else {
                Ok(sample_creds("recovered.trycloudflare.com", 0x33))
            }
        }),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![edge_addr],
        cert_pem: cert.cert_pem,
        timings: fast_timings(),
    });

    let edge_task = tokio::spawn(async move {
        let conn = ep.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        let _ = perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![3; 16],
                location_name: "HKG".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn.closed().await;
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    let err_state = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(s, RemoteTunnelState::Error { .. })
        })
        .await;
    assert!(matches!(
        err_state,
        RemoteTunnelState::Error {
            retry_in_secs: None,
            ..
        }
    ));

    // Must remain parked without spinning!
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(provision_calls.load(Ordering::SeqCst), 1);

    // Manual retry wakes it immediately and succeeds.
    handle.trigger_retry();
    let connected = collector
        .wait_for_state(Duration::from_secs(5), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            public_url,
            ..
        } if public_url == "https://recovered.trycloudflare.com:443"
    ));
    assert_eq!(provision_calls.load(Ordering::SeqCst), 2);

    handle.shutdown().await;
    edge_task.await.unwrap();
}

#[tokio::test]
async fn test_supervisor_sustained_outage_enters_error_with_60s_probe() {
    let cert = generate_mock_edge_cert();
    let (ep, edge_addr) = bind_mock_edge_endpoint(cert.server_config);
    let provision_calls = Arc::new(AtomicUsize::new(0));

    let backend = Arc::new(ScriptedBackend {
        provision_fn: Box::new(|idx| {
            if idx < 3 {
                Err(TunnelError::ProvisionNetwork(
                    "line1\nnetwork unreachable".to_string(),
                ))
            } else {
                Ok(sample_creds("after-outage.trycloudflare.com", 0x44))
            }
        }),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![edge_addr],
        cert_pem: cert.cert_pem,
        timings: fast_timings(),
    });

    let edge_task = tokio::spawn(async move {
        let conn = ep.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        let _ = perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![4; 16],
                location_name: "FRA".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn.closed().await;
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    let err_state = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(s, RemoteTunnelState::Error { .. })
        })
        .await;
    match err_state {
        RemoteTunnelState::Error {
            message,
            retry_in_secs,
        } => {
            assert_eq!(retry_in_secs, Some(60));
            assert!(message.contains("Unable to reach Cloudflare"));
            assert!(!message.contains('\n'));
        }
        other => panic!("expected Error with Some(60), got {other:?}"),
    }
    assert_eq!(provision_calls.load(Ordering::SeqCst), 3);

    // Logs must be sanitized and include an Error entry.
    let logs = collector.logs();
    assert!(logs.iter().any(|l| l.level == TunnelLogLevel::Error));
    for entry in &logs {
        assert!(!entry.message.contains('\n'));
        assert!(entry.message.chars().count() <= 200);
    }

    // Manual trigger_retry immediately wakes the 60s slow probe.
    handle.trigger_retry();
    let connected = collector
        .wait_for_state(Duration::from_secs(5), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected { public_url, .. }
        if public_url == "https://after-outage.trycloudflare.com:443"
    ));

    handle.shutdown().await;
    edge_task.await.unwrap();
}

#[tokio::test]
async fn test_supervisor_races_multiple_edges_and_selects_fastest() {
    let cert = generate_mock_edge_cert();
    // Edge #0: bound UDP socket that never responds (simulates blackholed/unresponsive edge).
    let blackhole_udp = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind blackhole udp");
    blackhole_udp
        .set_nonblocking(true)
        .expect("set nonblocking");
    let blackhole_addr = blackhole_udp.local_addr().expect("blackhole addr");

    // Edge #1: live mock QUIC edge responding immediately.
    let (live_ep, live_addr) = bind_mock_edge_endpoint(cert.server_config);
    let provision_calls = Arc::new(AtomicUsize::new(0));

    let backend = Arc::new(ScriptedBackend {
        provision_fn: Box::new(|_| Ok(sample_creds("race.trycloudflare.com", 0x55))),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![blackhole_addr, live_addr],
        cert_pem: cert.cert_pem,
        timings: fast_timings(),
    });

    let edge_task = tokio::spawn(async move {
        let conn = live_ep.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        let _ = perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![0x55; 16],
                location_name: "SJC".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn.closed().await;
    });

    let collector = EventCollector::new();
    let started = tokio::time::Instant::now();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(1), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "Happy-Eyeballs race must connect via edge #1 in < 1s despite blackholed edge #0 (took {elapsed:?})"
    );
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            ref public_url,
            edge_colo: Some(ref colo),
            ..
        } if public_url == "https://race.trycloudflare.com:443" && colo == "SJC"
    ));
    assert_eq!(provision_calls.load(Ordering::SeqCst), 1);

    // Confirm edge #0 was actually probed while edge #1 won the race.
    let mut pkt = [0u8; 2048];
    assert!(
        blackhole_udp.recv(&mut pkt).is_ok(),
        "expected blackholed edge #0 to have received at least one QUIC Initial datagram"
    );

    // Confirm logs show connection established via live_addr (edge #1).
    let logs = collector.logs();
    assert!(
        logs.iter()
            .any(|l| l.message.contains(&format!("Connected via {live_addr}"))),
        "expected Connected log naming live edge {live_addr}; logs: {logs:?}"
    );

    handle.shutdown().await;
    edge_task.await.unwrap();
    drop(blackhole_udp);
}

#[tokio::test]
async fn test_supervisor_race_winner_only_consumed_preserves_edupconn_rotation() {
    let cert = generate_mock_edge_cert();
    let blackhole_udp = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind blackhole udp");
    let blackhole_addr = blackhole_udp.local_addr().expect("blackhole addr");

    let (ep_dup, addr_dup) = bind_mock_edge_endpoint(cert.server_config.clone());
    let (ep_ok, addr_ok) = bind_mock_edge_endpoint(cert.server_config);
    let provision_calls = Arc::new(AtomicUsize::new(0));

    let backend = Arc::new(ScriptedBackend {
        provision_fn: Box::new(|_| Ok(sample_creds("race-edup.trycloudflare.com", 0x66))),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![blackhole_addr, addr_dup, addr_ok],
        cert_pem: cert.cert_pem,
        timings: fast_timings(),
    });

    // Edge #1 wins first race past blackhole #0, then responds EDUPCONN.
    let dup_task = tokio::spawn(async move {
        let conn = ep_dup.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        let _ = perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::Error(ConnectionError {
                cause: "EDUPCONN".to_string(),
                retry_after_ns: 0,
                should_retry: false,
            }),
        )
        .await;
    });

    // Edge #2 remains unconsumed after Edge #1 wins, and handles the EDUPCONN rotation.
    // Loop accepts in case a runner-up probe ever reaches Edge #2 under heavy CPU load.
    let ok_task = tokio::spawn(async move {
        while let Some(incoming) = ep_ok.accept().await {
            let Ok(conn) = incoming.await else {
                continue;
            };
            let Ok((mut s, mut r)) = conn.accept_bi().await else {
                continue;
            };
            let _ = perform_mock_control_handshake(
                &mut s,
                &mut r,
                ConnectionResponse::ConnectionDetails(ConnectionDetails {
                    uuid: vec![0x66; 16],
                    location_name: "YYZ".to_string(),
                    tunnel_is_remotely_managed: false,
                }),
            )
            .await;
            let _ = conn.closed().await;
            break;
        }
    });

    let collector = EventCollector::new();
    let started = tokio::time::Instant::now();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(2), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(2),
        "raced EDUPCONN rotation must complete promptly without re-provisioning (took {elapsed:?})"
    );
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            edge_colo: Some(ref colo),
            ..
        } if colo == "YYZ"
    ));
    assert_eq!(
        provision_calls.load(Ordering::SeqCst),
        1,
        "EDUPCONN rotation after race win must NOT re-provision"
    );

    handle.shutdown().await;
    dup_task.await.unwrap();
    ok_task.await.unwrap();
    drop(blackhole_udp);
}

#[tokio::test]
async fn test_supervisor_race_advances_full_batch_when_all_probes_fail() {
    let cert = generate_mock_edge_cert();
    let blackholes: Vec<std::net::UdpSocket> = (0..4)
        .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").expect("bind blackhole udp"))
        .collect();
    let mut edge_addrs: Vec<SocketAddr> = blackholes
        .iter()
        .map(|s| s.local_addr().expect("blackhole addr"))
        .collect();

    let (live_ep, live_addr) = bind_mock_edge_endpoint(cert.server_config);
    edge_addrs.push(live_addr);

    let provision_calls = Arc::new(AtomicUsize::new(0));
    let mut timings = fast_timings();
    timings.quic_handshake_timeout = Duration::from_millis(120);
    timings.edge_race_stagger = Duration::from_millis(10);

    let backend = Arc::new(ScriptedBackend {
        provision_fn: Box::new(|_| Ok(sample_creds("batch-fail.trycloudflare.com", 0x77))),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs,
        cert_pem: cert.cert_pem,
        timings,
    });

    let edge_task = tokio::spawn(async move {
        let conn = live_ep.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        let _ = perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![0x77; 16],
                location_name: "LHR".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn.closed().await;
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(2), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            edge_colo: Some(ref colo),
            ..
        } if colo == "LHR"
    ));
    assert_eq!(
        provision_calls.load(Ordering::SeqCst),
        1,
        "failing batch of 4 should advance to edge #4 on first retry without re-provisioning"
    );

    handle.shutdown().await;
    edge_task.await.unwrap();
    drop(blackholes);
}

/// Optional real-network smoke test against live `api.trycloudflare.com` and Cloudflare Edge.
/// Verifies both public HTTPS GET and public WSS handshake + echo over the live tunnel URL.
///
/// Run manually with:
/// `cargo test -p dorat-tunnel --test mock_edge_tests live_quick_tunnel_smoke -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn live_quick_tunnel_smoke() {
    use http_body_util::{BodyExt, Empty};
    use hyper::client::conn::http1;
    use hyper_util::rt::TokioIo;
    use rustls::pki_types::ServerName;
    use tokio_rustls::TlsConnector;

    ensure_crypto_provider();
    let collector = EventCollector::new();
    let handle = spawn_quick_tunnel(Arc::new(TestOrigin), collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(30), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    let public_url = match connected {
        RemoteTunnelState::Connected {
            provider: _,
            public_url,
            edge_colo,
            rtt_ms,
        } => {
            eprintln!("LIVE Quick Tunnel connected: {public_url} (colo={edge_colo:?}, rtt={rtt_ms:?}ms)");
            public_url
        }
        other => panic!("unexpected state: {other:?}"),
    };
    let hostname = public_url
        .strip_prefix("https://")
        .expect("https prefix")
        .strip_suffix(":443")
        .unwrap_or_else(|| public_url.strip_prefix("https://").unwrap())
        .to_string();

    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls_cfg = Arc::new(
        rustls::ClientConfig::builder_with_provider(ring_crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let connector = TlsConnector::from(tls_cfg);

    // Wait briefly for *.trycloudflare.com DNS propagation before querying system DNS
    // (macOS mDNSResponder negative-caches NXDOMAIN if queried immediately at t=0).
    tokio::time::sleep(Duration::from_secs(4)).await;

    // Verify HTTPS GET /smoke over the live public URL.
    let mut http_ok = false;
    for attempt in 1..=12 {
        match tokio::net::TcpStream::connect((hostname.as_str(), 443)).await {
            Ok(tcp) => {
                let sni = ServerName::try_from(hostname.clone()).unwrap();
                match connector.connect(sni, tcp).await {
                    Ok(tls) => {
                        let io = TokioIo::new(tls);
                        match http1::handshake(io).await {
                            Ok((mut sender, conn)) => {
                                tokio::spawn(async move {
                                    let _ = conn.await;
                                });
                                let req = http::Request::builder()
                                    .method(http::Method::GET)
                                    .uri("/smoke")
                                    .header(header::HOST, &hostname)
                                    .header(header::CONNECTION, "close")
                                    .body(Empty::<Bytes>::new())
                                    .unwrap();
                                match sender.send_request(req).await {
                                    Ok(resp) => {
                                        let status = resp.status();
                                        let body = resp
                                            .into_body()
                                            .collect()
                                            .await
                                            .unwrap()
                                            .to_bytes();
                                        if status == StatusCode::OK
                                            && body.as_ref() == b"<h1>hello dorat</h1>"
                                        {
                                            http_ok = true;
                                            break;
                                        }
                                        eprintln!("attempt {attempt}: status={status}");
                                    }
                                    Err(e) => eprintln!("attempt {attempt}: http err={e}"),
                                }
                            }
                            Err(e) => eprintln!("attempt {attempt}: handshake err={e}"),
                        }
                    }
                    Err(e) => eprintln!("attempt {attempt}: tls err={e}"),
                }
            }
            Err(e) => eprintln!("attempt {attempt}: tcp/dns err={e}"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    assert!(http_ok, "live HTTPS GET /smoke did not succeed over {public_url}");

    // Verify public WSS handshake + echo over wss://<hostname>/ws.
    let tcp = tokio::net::TcpStream::connect((hostname.as_str(), 443))
        .await
        .expect("WSS TCP connect");
    let sni = ServerName::try_from(hostname.clone()).unwrap();
    let tls = connector.connect(sni, tcp).await.expect("WSS TLS connect");
    let ws_req = http::Request::builder()
        .uri(format!("wss://{hostname}/ws"))
        .header(header::HOST, &hostname)
        .header(header::ORIGIN, &public_url)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(())
        .unwrap();
    let (mut ws, resp) = tokio_tungstenite::client_async(ws_req, tls)
        .await
        .expect("live WSS handshake");
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    ws.send(Message::Text("live-wss-smoke".into()))
        .await
        .unwrap();
    let reply = ws.next().await.unwrap().unwrap();
    assert_eq!(reply, Message::Text("echo:live-wss-smoke".into()));
    let _ = ws.close(None).await;

    handle.shutdown().await;
}

#[tokio::test]
async fn test_cloudflare_only_dns_nxdomain_reprovisions() {
    struct DnsScriptedBackend {
        provision_calls: Arc<AtomicUsize>,
        dns_calls: Arc<AtomicUsize>,
        edge_addr: SocketAddr,
        cert_pem: Vec<u8>,
        timings: SupervisorTimings,
    }
    impl TunnelBackend for DnsScriptedBackend {
        fn provision(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<QuickTunnelCredentials, TunnelError>> + Send>>
        {
            let n = self.provision_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let host = format!("dns-{n}.trycloudflare.com");
            Box::pin(async move { Ok(sample_creds(&host, 0x80 + n as u8)) })
        }
        fn discover_edge_addrs(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, TunnelError>> + Send>> {
            let addr = self.edge_addr;
            Box::pin(async move { Ok(vec![addr]) })
        }
        fn extra_root_certs_pem(&self) -> Option<Vec<u8>> {
            Some(self.cert_pem.clone())
        }
        fn timings(&self) -> SupervisorTimings {
            self.timings.clone()
        }
        fn verify_public_dns_enabled(&self) -> bool {
            true
        }
        fn probe_public_hostname_dns(
            &self,
            hostname: &str,
            _attempt: usize,
        ) -> Pin<Box<dyn Future<Output = Result<bool, TunnelError>> + Send>> {
            self.dns_calls.fetch_add(1, Ordering::SeqCst);
            let ok = hostname.starts_with("dns-2.");
            Box::pin(async move { Ok(ok) })
        }
    }

    let cert = generate_mock_edge_cert();
    let (live_ep, live_addr) = bind_mock_edge_endpoint(cert.server_config);
    let edge_task = tokio::spawn(async move {
        for i in 0..2 {
            let conn = live_ep.accept().await.unwrap().await.unwrap();
            let (mut s, mut r) = conn.accept_bi().await.unwrap();
            let _ = perform_mock_control_handshake(
                &mut s,
                &mut r,
                ConnectionResponse::ConnectionDetails(ConnectionDetails {
                    uuid: vec![0x81 + i; 16],
                    location_name: "SJC".to_string(),
                    tunnel_is_remotely_managed: false,
                }),
            )
            .await;
            let _ = conn.closed().await;
        }
    });

    let provision_calls = Arc::new(AtomicUsize::new(0));
    let dns_calls = Arc::new(AtomicUsize::new(0));
    let mut timings = fast_timings();
    timings.public_dns_initial_delay = Duration::from_millis(5);
    timings.public_dns_poll_interval = Duration::from_millis(10);
    timings.public_dns_timeout = Duration::from_millis(35);

    let backend = Arc::new(DnsScriptedBackend {
        provision_calls: Arc::clone(&provision_calls),
        dns_calls: Arc::clone(&dns_calls),
        edge_addr: live_addr,
        cert_pem: cert.cert_pem,
        timings,
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert_eq!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(dorat_core::protocol::TunnelProvider::Cloudflare),
            public_url: "https://dns-2.trycloudflare.com:443".to_string(),
            edge_colo: Some("SJC".to_string()),
            rtt_ms: match connected {
                RemoteTunnelState::Connected { rtt_ms, .. } => rtt_ms,
                _ => None,
            },
        }
    );
    assert!(provision_calls.load(Ordering::SeqCst) >= 2);
    assert!(dns_calls.load(Ordering::SeqCst) >= 2);

    handle.shutdown().await;
    edge_task.await.unwrap();
}

#[tokio::test]
async fn test_multi_provider_second_batch_edge_rotation() {
    struct FailingSshProvider;
    impl dorat_tunnel::SshTunnelProvider for FailingSshProvider {
        fn provider(&self) -> dorat_core::protocol::TunnelProvider {
            dorat_core::protocol::TunnelProvider::TunlOnline
        }
        fn connect(
            &self,
            _origin: Arc<dyn TunnelOrigin>,
            _cfg: dorat_tunnel::SshTunnelConfig,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Box<dyn dorat_tunnel::SshTunnelSession>, TunnelError>>
                    + Send,
            >,
        > {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                Err(TunnelError::SshConnect("slow ssh fail".into()))
            })
        }
    }

    struct MultiBatchBackend {
        provision_calls: Arc<AtomicUsize>,
        edge_addrs: Vec<SocketAddr>,
        cert_pem: Vec<u8>,
        timings: SupervisorTimings,
    }
    impl TunnelBackend for MultiBatchBackend {
        fn provision(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<QuickTunnelCredentials, TunnelError>> + Send>>
        {
            self.provision_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(sample_creds("batch2-multi.trycloudflare.com", 0x91)) })
        }
        fn discover_edge_addrs(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, TunnelError>> + Send>> {
            let addrs = self.edge_addrs.clone();
            Box::pin(async move { Ok(addrs) })
        }
        fn ssh_providers(&self) -> Vec<Arc<dyn dorat_tunnel::SshTunnelProvider>> {
            vec![Arc::new(FailingSshProvider)]
        }
        fn extra_root_certs_pem(&self) -> Option<Vec<u8>> {
            Some(self.cert_pem.clone())
        }
        fn timings(&self) -> SupervisorTimings {
            self.timings.clone()
        }
    }

    let cert = generate_mock_edge_cert();
    let blackholes: Vec<std::net::UdpSocket> = (0..4)
        .map(|_| std::net::UdpSocket::bind("127.0.0.1:0").expect("bind blackhole udp"))
        .collect();
    let mut edge_addrs: Vec<SocketAddr> = blackholes
        .iter()
        .map(|s| s.local_addr().expect("blackhole addr"))
        .collect();
    let (live_ep, live_addr) = bind_mock_edge_endpoint(cert.server_config);
    edge_addrs.push(live_addr);

    let edge_task = tokio::spawn(async move {
        let conn = live_ep.accept().await.unwrap().await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        let _ = perform_mock_control_handshake(
            &mut s,
            &mut r,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![0x91; 16],
                location_name: "FRA".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn.closed().await;
    });

    let provision_calls = Arc::new(AtomicUsize::new(0));
    let mut timings = fast_timings();
    timings.quic_handshake_timeout = Duration::from_millis(80);
    timings.edge_race_stagger = Duration::from_millis(5);
    timings.cloudflare_preference_window = Duration::from_secs(2);

    let backend = Arc::new(MultiBatchBackend {
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs,
        cert_pem: cert.cert_pem,
        timings,
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    let connected = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;
    assert!(matches!(
        connected,
        RemoteTunnelState::Connected {
            provider: Some(dorat_core::protocol::TunnelProvider::Cloudflare),
            edge_colo: Some(ref colo),
            ..
        } if colo == "FRA"
    ));
    assert_eq!(provision_calls.load(Ordering::SeqCst), 1);

    handle.shutdown().await;
    edge_task.await.unwrap();
    drop(blackholes);
}

#[tokio::test]
async fn test_permanent_registration_rejection_enters_error_and_waits_for_retry() {
    let cert = generate_mock_edge_cert();
    let (live_ep, live_addr) = bind_mock_edge_endpoint(cert.server_config);
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let edge_task = tokio::spawn(async move {
        for idx in 0..4 {
            let incoming = tokio::select! {
                biased;
                _ = stop_rx.changed() => break,
                res = tokio::time::timeout(Duration::from_secs(2), live_ep.accept()) => match res {
                    Ok(Some(incoming)) => incoming,
                    _ => break,
                },
            };
            let conn = tokio::select! {
                biased;
                _ = stop_rx.changed() => break,
                res = incoming => match res {
                    Ok(conn) => conn,
                    Err(_) if idx == 3 => break,
                    Err(e) => panic!("accept mock edge conn {idx}: {e}"),
                },
            };
            let (mut s, mut r) = tokio::select! {
                biased;
                _ = stop_rx.changed() => break,
                res = conn.accept_bi() => match res {
                    Ok(bi) => bi,
                    Err(_) if idx == 3 => break,
                    Err(e) => panic!("accept mock edge bi {idx}: {e}"),
                },
            };
            let reg_resp = ConnectionResponse::Error(dorat_tunnel::capnp_wire::ConnectionError {
                cause: "invalid tunnel token".to_string(),
                retry_after_ns: 0,
                should_retry: false,
            });
            if idx < 3 {
                let _ = perform_mock_control_handshake(&mut s, &mut r, reg_resp).await;
                let _ = conn.closed().await;
            } else {
                // Attempt 4 may be cancelled mid-handshake when the test shuts down the tunnel.
                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => break,
                    _ = perform_mock_control_handshake(&mut s, &mut r, reg_resp) => {
                        let _ = conn.closed().await;
                    }
                }
            }
        }
    });

    let provision_calls = Arc::new(AtomicUsize::new(0));
    let mut timings = fast_timings();
    timings.reprovision_cooldown = Duration::from_millis(15);
    timings.outage_probe_interval = Duration::from_secs(60);
    timings.outage_retry_in_secs = 60;
    timings.max_provision_failures_before_error = 3;

    let backend = Arc::new(ScriptedBackend {
        provision_fn: Box::new(|n| Ok(sample_creds(&format!("perm-{n}.trycloudflare.com"), 0xa1))),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![live_addr],
        cert_pem: cert.cert_pem,
        timings,
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    let err_state = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(s, RemoteTunnelState::Error { .. })
        })
        .await;
    assert!(matches!(
        err_state,
        RemoteTunnelState::Error {
            retry_in_secs: Some(60),
            ref message,
        } if message.contains("invalid tunnel token")
    ));
    assert_eq!(provision_calls.load(Ordering::SeqCst), 3);

    // Parked in 60s probe wait; trigger_retry immediately initiates a fresh provision cycle.
    handle.trigger_retry();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while provision_calls.load(Ordering::SeqCst) < 4 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(provision_calls.load(Ordering::SeqCst) >= 4);

    let _ = stop_tx.send(true);
    handle.shutdown().await;
    edge_task.await.unwrap();
}

#[tokio::test]
async fn test_fast_reconnect_streams_live_progress_before_connect_resolves() {
    let cert = generate_mock_edge_cert();
    let (live_ep, live_addr) = bind_mock_edge_endpoint(cert.server_config);
    let release_reg = Arc::new(Notify::new());
    let release_edge = Arc::clone(&release_reg);
    let edge_task = tokio::spawn(async move {
        // Connection 1: register cleanly, then close to trigger fast_reconnect_cloudflare.
        let conn1 = live_ep.accept().await.unwrap().await.unwrap();
        let (mut s1, mut r1) = conn1.accept_bi().await.unwrap();
        let _ = perform_mock_control_handshake(
            &mut s1,
            &mut r1,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![0xb1; 16],
                location_name: "SJC".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(25)).await;
        conn1.close(0u32.into(), b"force reconnect");

        // Connection 2: accept bi-stream and pause before returning ConnectionDetails.
        let conn2 = live_ep.accept().await.unwrap().await.unwrap();
        let (mut s2, mut r2) = conn2.accept_bi().await.unwrap();
        release_edge.notified().await;
        let _ = perform_mock_control_handshake(
            &mut s2,
            &mut r2,
            ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![0xb2; 16],
                location_name: "SJC".to_string(),
                tunnel_is_remotely_managed: false,
            }),
        )
        .await;
        let _ = conn2.closed().await;
    });

    let provision_calls = Arc::new(AtomicUsize::new(0));
    let mut timings = fast_timings();
    timings.reconnect_backoff_base = Duration::from_millis(10);
    timings.rpc_timeout = Duration::from_secs(5);

    let backend = Arc::new(ScriptedBackend {
        provision_fn: Box::new(|_| Ok(sample_creds("live-prog.trycloudflare.com", 0xb1))),
        provision_calls: Arc::clone(&provision_calls),
        edge_addrs: vec![live_addr],
        cert_pem: cert.cert_pem,
        timings,
    });

    let collector = EventCollector::new();
    let handle =
        spawn_quick_tunnel_with_backend(Arc::new(TestOrigin), backend, collector.callback());

    let _ = collector
        .wait_for_state(Duration::from_secs(3), |s| {
            matches!(s, RemoteTunnelState::Connected { .. })
        })
        .await;

    // Must observe live Registering stage while conn2 registration is still blocked on release_reg.
    let reg_state = tokio::time::timeout(
        Duration::from_millis(800),
        collector.wait_for_state(Duration::from_millis(800), |s| {
            matches!(
                s,
                RemoteTunnelState::Reconnecting {
                    stage: TunnelStage::Registering,
                    progress_pct: 85,
                    attempt: 1,
                    ..
                }
            )
        }),
    )
    .await;

    // Unblock edge before asserting so shutdown cleans up deterministically on failure too.
    release_reg.notify_one();
    assert!(
        reg_state.is_ok(),
        "fast_reconnect_cloudflare must stream TunnelStage::Registering while connect_with_cursor is in flight; observed: {:?}",
        collector.states()
    );

    // Wait for conn2 to reach Connected again (count == 2).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while collector
        .states()
        .iter()
        .filter(|s| matches!(s, RemoteTunnelState::Connected { .. }))
        .count()
        < 2
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        collector
            .states()
            .iter()
            .filter(|s| matches!(s, RemoteTunnelState::Connected { .. }))
            .count()
            >= 2
    );
    assert_eq!(provision_calls.load(Ordering::SeqCst), 1);

    handle.shutdown().await;
    edge_task.await.unwrap();
}
