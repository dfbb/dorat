//! Pure-Rust `russh 0.66` reverse SSH tunnel engine and provider profiles.

pub mod client;
pub mod parser;
pub mod providers;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use dorat_core::protocol::TunnelProvider;

use crate::error::TunnelError;
use crate::stream::TunnelOrigin;

pub use client::RusshTunnelProvider;
pub use parser::parse_provider_url;
pub use providers::{SshAuthKind, SshControlCommand, SshProviderProfile, default_ssh_providers};

/// Configuration passed to [`SshTunnelProvider::connect`].
#[derive(Debug, Clone)]
pub struct SshTunnelConfig {
    pub attempt_timeout: Duration,
    pub keepalive_interval: Duration,
    pub keepalive_max: usize,
}

impl Default for SshTunnelConfig {
    fn default() -> Self {
        Self {
            attempt_timeout: Duration::from_secs(12),
            keepalive_interval: Duration::from_secs(25),
            keepalive_max: 3,
        }
    }
}

/// Boxed future returned by [`SshTunnelProvider::connect`].
pub type SshConnectFuture =
    Pin<Box<dyn Future<Output = Result<Box<dyn SshTunnelSession>, TunnelError>> + Send>>;

/// Boxed future returned by [`SshTunnelSession::wait_closed`].
pub type SshClosedFuture = Pin<Box<dyn Future<Output = Result<(), TunnelError>> + Send>>;

/// Live SSH reverse-tunnel session (starts in Standby until [`Self::activate`] is called).
pub trait SshTunnelSession: Send + Sync + 'static {
    fn provider(&self) -> TunnelProvider;
    fn public_hostname(&self) -> &str;
    fn public_url(&self) -> String;
    fn initial_rtt_ms(&self) -> Option<u32>;
    fn activate(&self);
    fn wait_closed(&self) -> SshClosedFuture;
    fn shutdown(self: Box<Self>) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// Injectable SSH reverse-tunnel provider seam.
pub trait SshTunnelProvider: Send + Sync + 'static {
    fn provider(&self) -> TunnelProvider;

    fn connect(
        &self,
        origin: Arc<dyn TunnelOrigin>,
        config: SshTunnelConfig,
    ) -> SshConnectFuture;
}
