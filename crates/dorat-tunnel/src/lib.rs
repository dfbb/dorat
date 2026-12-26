//! Pure-Rust Cloudflare Quick Tunnel implementation (QUIC + Cap'n Proto RPC + HTTP/WebSocket).
//!
//! Built with 100% safe Rust (`#![forbid(unsafe_code)]`), zero external `cloudflared`
//! subprocess, and zero build-time `capnp` CLI dependency.

#![forbid(unsafe_code)]

pub mod api;
pub mod capnp_wire;
mod cloudflare_attempt;
pub mod discovery;
pub mod error;
pub mod quic;
pub mod rpc;
pub mod ssh;
pub mod stream;
pub mod supervisor;

pub use api::{QuickTunnelCredentials, parse_quick_tunnel_response, provision_quick_tunnel};
pub use error::TunnelError;
pub use quic::QuicBidiStream;
pub use ssh::{SshTunnelConfig, SshTunnelProvider, SshTunnelSession, default_ssh_providers};
pub use stream::{
    TunnelBiStream, TunnelHttpRequest, TunnelHttpResponse, TunnelIoStream, TunnelOrigin,
    TunnelWsDecision, TunnelWsRequest, TunnelWsUpgradeFn,
};
pub use supervisor::{
    DefaultTunnelBackend, QuickTunnelHandle, SupervisorTimings, TunnelBackend, TunnelEvent,
    sanitize_log_message, spawn_quick_tunnel, spawn_quick_tunnel_with_backend,
};
