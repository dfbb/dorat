//! Error classification for `dorat-tunnel`.
//!
//! All `Display` and `Debug` representations are strictly secret-free: they never
//! include `tunnel_secret`, remote passwords, or URL fragments.

use std::time::Duration;

/// Errors returned by Cloudflare Quick Tunnel provisioning, discovery, QUIC transport,
/// Cap'n Proto wire/RPC framing, and edge registration.
#[derive(Debug, thiserror::Error)]
pub enum TunnelError {
    /// Provisioning HTTP endpoint returned a non-2xx status code.
    #[error("tunnel provisioning HTTP {status}: {message}")]
    ProvisionHttpStatus {
        status: u16,
        message: String,
        retry_after: Option<Duration>,
        fatal: bool,
    },

    /// Provisioning API returned HTTP 200 with `success: false`.
    #[error("tunnel provisioning API error{}: {message}", code.map(|c| format!(" ({c})")).unwrap_or_default())]
    ProvisionApi { code: Option<i64>, message: String },

    /// Provisioning response body was malformed, truncated, or oversized.
    #[error("invalid tunnel provisioning response: {0}")]
    ProvisionInvalidResponse(String),

    /// Network / TLS / HTTP transport error while talking to `api.trycloudflare.com`.
    #[error("tunnel provisioning network error: {0}")]
    ProvisionNetwork(String),

    /// Provisioning request exceeded the 15s total timeout.
    #[error("tunnel provisioning timed out")]
    ProvisionTimeout,

    /// Edge discovery over DoT SRV and system DNS failed.
    #[error("edge discovery failed: {0}")]
    Discovery(String),

    /// Provisioned public tunnel hostname did not resolve in DNS before timeout.
    #[error("public tunnel hostname {hostname} failed DNS readiness check: {detail}")]
    PublicDnsNotReady { hostname: String, detail: String },

    /// Fatal TLS / root CA configuration failure.
    #[error("TLS configuration error: {0}")]
    TlsConfig(String),

    /// Fatal local UDP socket bind failure.
    #[error("failed to bind local UDP socket: {0}")]
    UdpBind(String),

    /// QUIC connection establishment or TLS handshake failed.
    #[error("QUIC connect failed: {0}")]
    QuicConnect(String),

    /// Active QUIC connection dropped or timed out.
    #[error("QUIC connection closed: {0}")]
    QuicConnection(String),

    /// Cap'n Proto wire framing or decoding failure.
    #[error("Cap'n Proto codec error: {0}")]
    Capnp(String),

    /// Cap'n Proto RPC sequencing or framing protocol violation.
    #[error("RPC protocol error: {0}")]
    RpcProtocol(String),

    /// Remote RPC server returned an exception for a call.
    #[error("RPC remote exception: {0}")]
    RpcRemoteException(String),

    /// Remote RPC server sent `Message::abort`.
    #[error("RPC aborted (type {error_type}): {reason}")]
    RpcAbort { reason: String, error_type: u16 },

    /// Individual RPC round-trip exceeded its timeout.
    #[error("RPC call timed out")]
    RpcTimeout,

    /// Edge returned `ConnectionError { cause: "EDUPCONN" }` (rotate edge IP immediately).
    #[error("edge reported duplicate connection (EDUPCONN)")]
    DuplicateConnection,

    /// Edge rejected `registerConnection` with a `ConnectionError`.
    #[error("edge rejected tunnel registration: {cause}")]
    RegistrationRejected {
        cause: String,
        retry_after: Option<Duration>,
        should_retry: bool,
    },

    /// SSH TCP connect or transport handshake failed.
    #[error("SSH connect failed: {0}")]
    SshConnect(String),

    /// SSH server presented a host key that did not match the pinned SHA-256 fingerprint.
    #[error("SSH host key mismatch for {provider} (got {fingerprint})")]
    SshHostKeyMismatch {
        provider: &'static str,
        fingerprint: String,
    },

    /// SSH authentication failed.
    #[error("SSH authentication failed: {0}")]
    SshAuth(String),

    /// SSH reverse-forwarding or tunnel URL discovery protocol error.
    #[error("SSH tunnel protocol error: {0}")]
    SshProtocol(String),

    /// SSH connection, handshake, auth, or URL discovery timed out.
    #[error("SSH tunnel attempt timed out")]
    SshTimeout,

    /// Active or standby SSH tunnel session closed unexpectedly.
    #[error("SSH tunnel closed: {0}")]
    SshClosed(String),

    /// Underlying I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl TunnelError {
    /// Returns `true` if this error is fatal/non-retryable and should park the supervisor
    /// in `RemoteTunnelState::Error { retry_in_secs: None }` until manually retried.
    ///
    /// Includes HTTP 400/401/403 (and other non-408/non-429 4xx) provisioning rejections,
    /// invalid TLS root configuration, and local UDP socket bind failures.
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::TlsConfig(_)
                | Self::UdpBind(_)
                | Self::ProvisionHttpStatus { fatal: true, .. }
        )
    }

    /// Returns `true` when the Cloudflare edge reported `EDUPCONN`, indicating the
    /// supervisor should rotate to another edge IP immediately without re-provisioning.
    pub fn is_duplicate_connection(&self) -> bool {
        matches!(self, Self::DuplicateConnection)
    }

    /// Returns the server-advised backoff delay (`Retry-After` on HTTP 429/5xx, or
    /// `ConnectionError.retryAfter` on registration rejection), if any.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::ProvisionHttpStatus { retry_after, .. } => *retry_after,
            Self::RegistrationRejected { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// Returns `true` when an edge registration error explicitly indicated that the tunnel
    /// credentials cannot be retried and should be re-provisioned.
    pub fn is_permanent_registration_error(&self) -> bool {
        matches!(
            self,
            Self::RegistrationRejected {
                should_retry: false,
                ..
            }
        )
    }
}
