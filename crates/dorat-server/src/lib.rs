pub mod agent_status;
pub mod announcement;
mod client_hub;
pub mod client_outbound;
pub mod closed_tabs;
pub mod history;
pub mod http;
pub mod ipc;
pub mod manager;
pub mod mqtt5;
pub mod remote_access;
pub mod session;
mod shell_history_sync;
pub mod web_assets;

pub use announcement::{
    ANNOUNCEMENT_RETRY_BACKOFF_SECS, AnnouncementChannel, AnnouncementChannels, AnnouncementConfig,
    AnnouncementTarget, DiscoveryPublishError, EndpointAnnouncementHandle, HttpsNtfyChannel,
    MockAnnouncementChannel, Mqtt5TlsChannel,
};
pub use client_outbound::{
    ClientOutbound, ClientSender, CloseMode, HISTORY_INTERLEAVE_INTERVAL, HistoryCursor,
    MAX_GLOBAL_SNAPSHOT_BYTES, MAX_OUTBOUND_BYTES, MAX_OUTBOUND_FRAMES, REMOTE_HISTORY_MAX_BYTES,
    REMOTE_HISTORY_MAX_CHUNKS, REMOTE_HISTORY_WINDOW, RemoteHistoryPacer, SnapshotBudget,
    SnapshotBudgetLease, create_client_outbound, create_client_outbound_with_limits,
};
pub use history::{HistoryThresholds, HistoryWriter};
pub use http::{
    HttpError, InboundRequest, RemoteHttpHandle, RemoteRequestPipeline, RequestOutcome,
    RequestTransport, ServerTunnelOrigin, UpgradedWsConnection, is_allowed_bootstrap_origin,
    select_server_close_frame, spawn_remote_http,
};
pub use ipc::{
    ensure_local_server_running, ensure_local_server_running_with_history_dir,
    is_local_server_running, run_server, run_server_with_manager, send_server_admin_cmd,
};
pub use manager::{ServerManager, ServerOpts, ServerStatus, TunnelSpawner};
pub use remote_access::{
    EnsuredPassword, ReconcileOutcome, RemoteAccessCoordinator, RemoteAccessError,
    RemoteAccessHost, RemoteAccessOptions, RemoteAccessPorts, RemoteAccessSnapshot,
    RemoteAccessSpec, RetryOutcome,
};
pub use session::{
    CONTINUATION_GROUND_WAIT, CONTINUATION_MAX_BYTES, DEFAULT_EVENT_RING_BYTES,
    FORMATTER_MAX_SCROLLBACK_ROWS, IDLE_COMPRESS_AFTER, TabSession, ghostty_theme_to_vt,
};

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("local server is already running for this state directory")]
    AlreadyRunning,
    #[error("local server is not running")]
    NotRunning,
    #[error("failed to spawn background server: {0}")]
    SpawnFailed(String),
    #[error("timed out waiting for background server to become ready")]
    StartupTimeout,
    #[error("protocol error: {0}")]
    Protocol(#[from] dorat_core::protocol::ProtocolError),
    #[error("vt error: {0}")]
    Vt(#[from] dorat_vt::VtError),
    #[error("http error: {0}")]
    Http(#[from] crate::http::HttpError),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unexpected response from server: {0}")]
    UnexpectedResponse(String),
}
