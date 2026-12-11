//! Contract stub for Wave 3 (`w3-server-http`) HTTP/WebSocket remote entry.
//!
//! Task 6 (`w2-server-core`) defines the stable `RemoteHttpHandle`, `HttpError`,
//! and `spawn_remote_http` signatures consumed by `ServerManager`; Wave 3 will
//! replace the body with the full `hyper` + `tokio-tungstenite` server.

use std::sync::Arc;

use dorat_core::config::RemoteConfig;
use dorat_core::security::{SecurityError, validate_password_strength, validate_remote_bind_addr};
use tokio::sync::oneshot;

use crate::manager::ServerManager;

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
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl RemoteHttpHandle {
    pub fn new(listen_addr: String, shutdown_tx: oneshot::Sender<()>) -> Self {
        Self {
            listen_addr,
            shutdown_tx: Some(shutdown_tx),
        }
    }

    pub fn listen_addr(&self) -> &str {
        &self.listen_addr
    }

    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for RemoteHttpHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Validates `RemoteConfig` and starts the remote HTTP/WebSocket server.
///
/// Wave 2 stub validates security policy and returns `Err(HttpError::Unavailable)`
/// until Wave 3 (`w3-server-http`) wires the real HTTP/WS listener.
pub async fn spawn_remote_http(
    cfg: &RemoteConfig,
    _manager: Arc<ServerManager>,
) -> Result<RemoteHttpHandle, HttpError> {
    if !cfg.enabled {
        return Err(HttpError::Disabled);
    }
    validate_password_strength(&cfg.password)?;
    let _bind_ip = validate_remote_bind_addr(&cfg.bind_addr, cfg.allow_insecure_http)?;
    Err(HttpError::Unavailable(
        "remote HTTP/WS server is implemented in Wave 3".to_string(),
    ))
}
