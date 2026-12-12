//! `Send`-safe sequential Cap'n Proto RPC client for Cloudflare Tunnel registration
//! over QUIC control stream (Stream 0).

use std::sync::OnceLock;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::capnp_wire::{
    ClientInfo, ConnectionDetails, ConnectionOptions, ConnectionResponse, RpcCapDescriptor,
    RpcMessage, RpcReturn, RpcReturnKind, TunnelAuth, decode_register_connection_response_from_return,
    decode_rpc_message, encode_bootstrap, encode_finish, encode_register_connection_call,
    encode_release, encode_unregister_connection_call, read_framed_message, write_framed_message,
};
use crate::error::TunnelError;

/// Default per-RPC timeout matching `cloudflared`'s `--rpc-timeout` (5s).
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum accepted Cap'n Proto RPC frame size on the control stream (1 MiB).
pub const MAX_RPC_FRAME_BYTES: usize = 1024 * 1024;
/// Edge error cause marker indicating duplicate tunnel connection on an edge node.
pub const DUPLICATE_CONNECTION_CAUSE: &str = "EDUPCONN";

/// Exact 5 default `cloudflared` feature strings advertised at registration.
pub const DEFAULT_CLOUDFLARED_FEATURES: &[&str] = &[
    "allow_remote_config",
    "serialized_headers",
    "support_datagram_v2",
    "support_quic_eof",
    "management_logs",
];

const MAX_SKIPPED_ASYNC_MESSAGES: usize = 16;

/// Returns the process-stable 16-byte connector client UUID (`OnceLock`), matching
/// `cloudflared`'s per-process connector identifier semantics.
pub fn process_client_id() -> &'static [u8; 16] {
    static CLIENT_ID: OnceLock<[u8; 16]> = OnceLock::new();
    CLIENT_ID.get_or_init(|| {
        let mut id = [0u8; 16];
        let _ = getrandom::fill(&mut id);
        // Set RFC 4122 version 4 / variant 1 bits for clean UUID formatting on edge logs.
        id[6] = (id[6] & 0x0f) | 0x40;
        id[8] = (id[8] & 0x3f) | 0x80;
        id
    })
}

/// Builds default `ConnectionOptions` with the exact 5 `cloudflared` default features,
/// process-stable 16B `client_id`, package version, and platform-neutral `{OS}/{ARCH}`.
pub fn default_connection_options(
    origin_local_ip: Vec<u8>,
    num_previous_attempts: u8,
) -> ConnectionOptions {
    ConnectionOptions {
        client: ClientInfo {
            client_id: process_client_id().to_vec(),
            features: DEFAULT_CLOUDFLARED_FEATURES
                .iter()
                .map(|&s| s.to_string())
                .collect(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            arch: format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH),
        },
        origin_local_ip,
        replace_existing: false,
        compression_quality: 0,
        num_previous_attempts,
    }
}

/// `Send`-safe sequential Cap'n Proto RPC client for `RegistrationServer`.
pub struct TunnelRpcClient<S> {
    stream: S,
    next_question_id: u32,
    bootstrap_import_id: Option<u32>,
    timeout: Duration,
}

impl<S> TunnelRpcClient<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    /// Creates a new sequential RPC client with the default 5s per-RPC timeout.
    pub fn new(stream: S) -> Self {
        Self::new_with_timeout(stream, DEFAULT_RPC_TIMEOUT)
    }

    /// Creates a new sequential RPC client with an explicit per-RPC timeout.
    pub fn new_with_timeout(stream: S, timeout: Duration) -> Self {
        Self {
            stream,
            next_question_id: 0,
            bootstrap_import_id: None,
            timeout,
        }
    }

    /// Bootstraps the edge's main `RegistrationServer` capability and records its import ID (`0`).
    pub async fn bootstrap(&mut self) -> Result<u32, TunnelError> {
        if self.bootstrap_import_id.is_some() {
            return Err(TunnelError::RpcProtocol("bootstrap called twice".into()));
        }
        let question_id = self.alloc_question_id();
        let req = encode_bootstrap(question_id);
        let timeout = self.timeout;

        let (_frame, ret) = tokio::time::timeout(timeout, async {
            write_framed_message(&mut self.stream, &req).await?;
            self.read_matching_return(question_id).await
        })
        .await
        .map_err(|_| TunnelError::RpcTimeout)??;

        match ret.kind {
            RpcReturnKind::Results(payload) => {
                let cap_idx = payload.content_capability.unwrap_or(0) as usize;
                let has_cap = matches!(
                    payload.cap_table.get(cap_idx),
                    Some(RpcCapDescriptor::SenderHosted(_) | RpcCapDescriptor::SenderPromise(_))
                );
                if !has_cap {
                    let _ = self.send_finish(question_id, true).await;
                    return Err(TunnelError::RpcProtocol(
                        "bootstrap return carried no exported capability".into(),
                    ));
                }
                self.bootstrap_import_id = Some(0);
                self.send_finish(question_id, false).await?;
                Ok(0)
            }
            RpcReturnKind::Exception(exc) => {
                let _ = self.send_finish(question_id, true).await;
                Err(TunnelError::RpcRemoteException(exc.reason))
            }
            other => {
                let _ = self.send_finish(question_id, true).await;
                Err(TunnelError::RpcProtocol(format!(
                    "unexpected bootstrap return kind: {other:?}"
                )))
            }
        }
    }

    /// Invokes `RegistrationServer.registerConnection` and returns the raw `ConnectionResponse`.
    pub async fn register_connection_raw(
        &mut self,
        auth: &TunnelAuth,
        tunnel_id: &[u8; 16],
        conn_index: u8,
        options: &ConnectionOptions,
    ) -> Result<ConnectionResponse, TunnelError> {
        let import_id = self
            .bootstrap_import_id
            .ok_or_else(|| TunnelError::RpcProtocol("register_connection before bootstrap".into()))?;
        let question_id = self.alloc_question_id();
        let req = encode_register_connection_call(
            question_id,
            import_id,
            auth,
            tunnel_id,
            conn_index,
            options,
        );
        let timeout = self.timeout;

        let (frame, ret) = tokio::time::timeout(timeout, async {
            write_framed_message(&mut self.stream, &req).await?;
            self.read_matching_return(question_id).await
        })
        .await
        .map_err(|_| TunnelError::RpcTimeout)??;

        match ret.kind {
            RpcReturnKind::Results(_) => {
                let decoded = decode_register_connection_response_from_return(&frame)?;
                self.send_finish(question_id, false).await?;
                Ok(decoded)
            }
            RpcReturnKind::Exception(exc) => {
                let _ = self.send_finish(question_id, true).await;
                Err(TunnelError::RpcRemoteException(exc.reason))
            }
            other => {
                let _ = self.send_finish(question_id, true).await;
                Err(TunnelError::RpcProtocol(format!(
                    "unexpected registerConnection return kind: {other:?}"
                )))
            }
        }
    }

    /// Invokes `RegistrationServer.registerConnection` and classifies edge errors:
    /// - `ConnectionDetails` -> `Ok(details)`
    /// - `ConnectionError { cause: "EDUPCONN", .. }` -> `Err(TunnelError::DuplicateConnection)`
    /// - Other `ConnectionError` -> `Err(TunnelError::RegistrationRejected { .. })`
    pub async fn register_connection(
        &mut self,
        auth: &TunnelAuth,
        tunnel_id: &[u8; 16],
        conn_index: u8,
        options: &ConnectionOptions,
    ) -> Result<ConnectionDetails, TunnelError> {
        match self
            .register_connection_raw(auth, tunnel_id, conn_index, options)
            .await?
        {
            ConnectionResponse::ConnectionDetails(details) => Ok(details),
            ConnectionResponse::Error(err) => {
                if err.cause == DUPLICATE_CONNECTION_CAUSE {
                    return Err(TunnelError::DuplicateConnection);
                }
                let retry_after = if err.retry_after_ns > 0 {
                    Some(Duration::from_nanos(err.retry_after_ns as u64))
                } else {
                    None
                };
                Err(TunnelError::RegistrationRejected {
                    cause: err.cause,
                    retry_after,
                    should_retry: err.should_retry,
                })
            }
        }
    }

    /// Invokes `RegistrationServer.unregisterConnection` (`methodId = 1`).
    pub async fn unregister_connection(&mut self) -> Result<(), TunnelError> {
        let import_id = self.bootstrap_import_id.ok_or_else(|| {
            TunnelError::RpcProtocol("unregister_connection before bootstrap".into())
        })?;
        let question_id = self.alloc_question_id();
        let req = encode_unregister_connection_call(question_id, import_id);
        let timeout = self.timeout;

        let (_frame, ret) = tokio::time::timeout(timeout, async {
            write_framed_message(&mut self.stream, &req).await?;
            self.read_matching_return(question_id).await
        })
        .await
        .map_err(|_| TunnelError::RpcTimeout)??;

        match ret.kind {
            RpcReturnKind::Results(_) => {
                self.send_finish(question_id, false).await?;
                Ok(())
            }
            RpcReturnKind::Exception(exc) => {
                let _ = self.send_finish(question_id, true).await;
                Err(TunnelError::RpcRemoteException(exc.reason))
            }
            other => {
                let _ = self.send_finish(question_id, true).await;
                Err(TunnelError::RpcProtocol(format!(
                    "unexpected unregisterConnection return kind: {other:?}"
                )))
            }
        }
    }

    /// Consumes the RPC client and returns the underlying stream without sending `release`.
    pub fn into_inner(self) -> S {
        self.stream
    }

    /// Sends `rpc::Message::release` for the bootstrapped capability (`id = 0, count = 1`)
    /// and returns the underlying stream so the caller can finish/drain before closing QUIC.
    pub async fn close_into_inner(mut self) -> Result<S, TunnelError> {
        if let Some(import_id) = self.bootstrap_import_id.take() {
            let rel = encode_release(import_id, 1);
            let timeout = self.timeout;
            tokio::time::timeout(timeout, write_framed_message(&mut self.stream, &rel))
                .await
                .map_err(|_| TunnelError::RpcTimeout)??;
        }
        Ok(self.stream)
    }

    /// Sends `rpc::Message::release` for the bootstrapped capability (`id = 0, count = 1`)
    /// and closes the client.
    pub async fn close(self) -> Result<(), TunnelError> {
        let _ = self.close_into_inner().await?;
        Ok(())
    }

    fn alloc_question_id(&mut self) -> u32 {
        let q = self.next_question_id;
        self.next_question_id = self.next_question_id.wrapping_add(1);
        q
    }

    async fn send_finish(
        &mut self,
        question_id: u32,
        release_result_caps: bool,
    ) -> Result<(), TunnelError> {
        let frame = encode_finish(question_id, release_result_caps);
        let timeout = self.timeout;
        tokio::time::timeout(timeout, write_framed_message(&mut self.stream, &frame))
            .await
            .map_err(|_| TunnelError::RpcTimeout)??;
        Ok(())
    }

    async fn read_matching_return(
        &mut self,
        expected_question: u32,
    ) -> Result<(Vec<u8>, RpcReturn), TunnelError> {
        for _ in 0..MAX_SKIPPED_ASYNC_MESSAGES {
            let frame = read_framed_message(&mut self.stream, MAX_RPC_FRAME_BYTES).await?;
            match decode_rpc_message(&frame)? {
                RpcMessage::Return(ret) => {
                    if ret.answer_id != expected_question {
                        return Err(TunnelError::RpcProtocol(format!(
                            "answer id {} does not match expected question {expected_question}",
                            ret.answer_id
                        )));
                    }
                    return Ok((frame, ret));
                }
                RpcMessage::Abort(exc) => {
                    return Err(TunnelError::RpcAbort {
                        reason: exc.reason,
                        error_type: exc.error_type,
                    });
                }
                RpcMessage::Finish { .. }
                | RpcMessage::Resolve
                | RpcMessage::Disembargo
                | RpcMessage::Unimplemented
                | RpcMessage::Release { .. } => {
                    tracing::debug!("ignoring asynchronous RPC control message while awaiting return");
                    continue;
                }
                other => {
                    return Err(TunnelError::RpcProtocol(format!(
                        "unexpected RPC message while awaiting return: {other:?}"
                    )));
                }
            }
        }
        Err(TunnelError::RpcProtocol(
            "too many non-return RPC messages while awaiting reply".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capnp_wire::{
        ConnectionError, METHOD_REGISTER_CONNECTION, METHOD_UNREGISTER_CONNECTION,
        REGISTRATION_SERVER_INTERFACE_ID, decode_register_connection_params_from_call,
        encode_bootstrap_return, encode_empty_return, encode_register_connection_return,
    };

    #[tokio::test]
    async fn test_rpc_client_bootstrap_register_unregister_over_duplex() {
        let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);

        let server_task = tokio::spawn(async move {
            // 1. Expect Bootstrap(q=0)
            let f0 = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap();
            assert_eq!(
                decode_rpc_message(&f0).unwrap(),
                RpcMessage::Bootstrap { question_id: 0 }
            );
            write_framed_message(&mut server_io, &encode_bootstrap_return(0, 0))
                .await
                .unwrap();

            // 2. Expect Finish(q=0, release_result_caps=false)
            let f1 = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap();
            assert_eq!(
                decode_rpc_message(&f1).unwrap(),
                RpcMessage::Finish {
                    question_id: 0,
                    release_result_caps: false,
                }
            );

            // 3. Expect Call(q=1, registerConnection)
            let f2 = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap();
            match decode_rpc_message(&f2).unwrap() {
                RpcMessage::Call(call) => {
                    assert_eq!(call.question_id, 1);
                    assert_eq!(call.target_imported_cap, Some(0));
                    assert_eq!(call.interface_id, REGISTRATION_SERVER_INTERFACE_ID);
                    assert_eq!(call.method_id, METHOD_REGISTER_CONNECTION);
                }
                other => panic!("expected Call, got {other:?}"),
            }
            let params = decode_register_connection_params_from_call(&f2).unwrap();
            assert_eq!(params.auth.account_tag, "acct-demo");
            assert_eq!(params.auth.tunnel_secret, b"super-secret-bytes");
            assert_eq!(params.tunnel_id, [0x42u8; 16]);
            assert_eq!(params.conn_index, 0);
            assert_eq!(
                params.options.client.features,
                DEFAULT_CLOUDFLARED_FEATURES
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
            );
            assert_eq!(params.options.client.client_id.len(), 16);

            let details = ConnectionResponse::ConnectionDetails(ConnectionDetails {
                uuid: vec![0x99u8; 16],
                location_name: "SJC".to_string(),
                tunnel_is_remotely_managed: false,
            });
            write_framed_message(&mut server_io, &encode_register_connection_return(1, &details))
                .await
                .unwrap();

            // 4. Expect Finish(q=1, release=false)
            let f3 = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap();
            assert_eq!(
                decode_rpc_message(&f3).unwrap(),
                RpcMessage::Finish {
                    question_id: 1,
                    release_result_caps: false,
                }
            );

            // 5. Expect Call(q=2, unregisterConnection)
            let f4 = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap();
            match decode_rpc_message(&f4).unwrap() {
                RpcMessage::Call(call) => {
                    assert_eq!(call.question_id, 2);
                    assert_eq!(call.target_imported_cap, Some(0));
                    assert_eq!(call.interface_id, REGISTRATION_SERVER_INTERFACE_ID);
                    assert_eq!(call.method_id, METHOD_UNREGISTER_CONNECTION);
                }
                other => panic!("expected unregister Call, got {other:?}"),
            }
            write_framed_message(&mut server_io, &encode_empty_return(2))
                .await
                .unwrap();

            // 6. Expect Finish(q=2, release=false)
            let f5 = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap();
            assert_eq!(
                decode_rpc_message(&f5).unwrap(),
                RpcMessage::Finish {
                    question_id: 2,
                    release_result_caps: false,
                }
            );

            // 7. Expect Release(id=0, reference_count=1)
            let f6 = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap();
            assert_eq!(
                decode_rpc_message(&f6).unwrap(),
                RpcMessage::Release {
                    id: 0,
                    reference_count: 1,
                }
            );
        });

        let mut client = TunnelRpcClient::new(client_io);
        assert_eq!(client.bootstrap().await.unwrap(), 0);

        let auth = TunnelAuth {
            account_tag: "acct-demo".to_string(),
            tunnel_secret: b"super-secret-bytes".to_vec(),
        };
        let opts = default_connection_options(vec![127, 0, 0, 1], 0);
        let details = client
            .register_connection(&auth, &[0x42u8; 16], 0, &opts)
            .await
            .unwrap();
        assert_eq!(details.location_name, "SJC");
        assert_eq!(details.uuid, vec![0x99u8; 16]);

        client.unregister_connection().await.unwrap();
        client.close().await.unwrap();
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn test_rpc_client_classifies_edupconn_as_duplicate_connection() {
        let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);

        let server_task = tokio::spawn(async move {
            let _ = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap();
            write_framed_message(&mut server_io, &encode_bootstrap_return(0, 0))
                .await
                .unwrap();
            let _ = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap(); // Finish(0)
            let _ = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap(); // Call(1)
            let err_resp = ConnectionResponse::Error(ConnectionError {
                cause: DUPLICATE_CONNECTION_CAUSE.to_string(),
                retry_after_ns: 0,
                should_retry: false,
            });
            write_framed_message(&mut server_io, &encode_register_connection_return(1, &err_resp))
                .await
                .unwrap();
            let _ = read_framed_message(&mut server_io, MAX_RPC_FRAME_BYTES)
                .await
                .unwrap(); // Finish(1)
        });

        let mut client = TunnelRpcClient::new(client_io);
        client.bootstrap().await.unwrap();
        let auth = TunnelAuth {
            account_tag: "acct".to_string(),
            tunnel_secret: b"sec".to_vec(),
        };
        let opts = default_connection_options(vec![127, 0, 0, 1], 0);
        let err = client
            .register_connection(&auth, &[1u8; 16], 0, &opts)
            .await
            .unwrap_err();
        assert!(err.is_duplicate_connection());
        server_task.await.unwrap();
    }

    #[test]
    fn test_process_client_id_is_stable() {
        let id1 = process_client_id();
        let id2 = process_client_id();
        assert_eq!(id1, id2);
        assert_eq!(id1.len(), 16);
    }
}
