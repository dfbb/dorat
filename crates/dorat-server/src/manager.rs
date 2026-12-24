use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dorat_core::attachment::{
    AttachmentError, AttachmentStore, MAX_ATTACHMENT_BYTES, ShellFlavor, ShellOs,
    detect_image_format, escape_path_for_flavor,
};
use dorat_core::config::{
    Config, ConfigWriteError, MAX_SSH_HOST_COMMAND_BYTES, MAX_SSH_HOST_TITLE_CHARS, RemoteConfig,
    default_config_path, effective_scrollback_max_bytes, ensure_remote_password_populated,
    load_config_lenient, update_config_in_place_batch,
};
use dorat_core::fixed_url::FixedUrlIdentity;
use dorat_core::grid::{MIN_COLS, MIN_ROWS};
use dorat_core::history_crypto::{HistoryCipherProvider, HistoryKeyStore, KeyStoreMode};
use dorat_core::history_format::{
    CheckpointHeader, compact_shell_history, encode_checkpoint, is_safe_tab_id,
};
use dorat_core::icons::{
    DEFAULT_WORKSPACE_ICON_ID, normalize_workspace_icon_id, pick_random_workspace_icon_id,
};
use dorat_core::protocol::{
    ClientControl, ClientKind, MAX_REMOTE_HOST_CONFIG_PATCHES, MAX_TUNNEL_LOG_ENTRIES,
    PROTOCOL_VERSION, RemoteHostConfig, RemoteHostConfigPatch, RemoteTunnelState, ResizeReason,
    ServerControl, TabGridSize, TunnelLogEntry, TunnelLogLevel, WireFrame, read_ipc_frame,
    write_ipc_frame,
};
use dorat_core::remote_store::load_or_create_fixed_url_identity;
use dorat_core::security::{
    AuthGuard, TrustedProxy, validate_password_strength,
};
use dorat_core::theme::{WebThemePayload, resolve_theme_spec, resolve_theme_watch_targets};
use dorat_core::workspace::{
    PaneRuntimeStatus, StoreError, TabAgentStatus, TabId, TabMeta, Workspace, WorkspaceId,
    WorkspaceStore, cwd_display_leaf, parse_osc7_uri_to_local_path,
};
use dorat_pty::shell_hook::{ShellKind, detect_shell_kind, resolve_user_shell_history_path};
use dorat_pty::{PtyHandle, PtyOutputMsg, PtySize, PtySpawnOpts, spawn_pty};
use dorat_tunnel::{QuickTunnelHandle, TunnelEvent, TunnelOrigin, spawn_quick_tunnel};
use dorat_vt::{
    ProgramStatusReport, ProgressReportState, SemanticPromptEvent, SemanticPromptKind,
    TerminalEvent, ThemeColors,
};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex as TokioMutex, Notify, Semaphore, mpsc, watch};

use crate::ServerError;
use crate::agent_status::notification_content::NotificationContext;
use crate::agent_status::notifications::{AttentionCategory, NotificationRouter};
use crate::agent_status::{TrackerTimerHint, is_real_user_pty_input};
use crate::closed_tabs::{ClosedLocalTabs, ClosedTabEntry, is_remote_or_multiplexer_process};
use crate::history::{CaptureCallback, CaptureOutcome, HistoryWriter, StateSaveCallback};
use crate::http::{RemoteHttpHandle, ServerTunnelOrigin, spawn_remote_http};
use crate::ntfy_sync::{
    HttpsNtfyPublisher, Mqtt5TlsPublisher, MqttPublisher, NtfyPublisher, NtfySyncConfig,
    NtfySyncHandle, NtfySyncTarget,
};
use crate::session::{
    CONTINUATION_MAX_BYTES, ClientOutbound, ClientSender, IDLE_COMPRESS_AFTER,
    MAX_GLOBAL_SNAPSHOT_BYTES, SnapshotBudget, TabSession, TabStatusUpdate, create_client_outbound,
    create_client_outbound_with_limits, ghostty_theme_to_vt,
};

const DEFAULT_WORKSPACE_COLOR: &str = "#89b4fa";
const DEFAULT_CELL_W_PX: u32 = 8;
const DEFAULT_CELL_H_PX: u32 = 16;
const CONFIG_RELOAD_DEBOUNCE: Duration = Duration::from_millis(200);
const CWD_SAMPLE_MIN_INTERVAL: Duration = Duration::from_secs(1);
const PTY_COALESCE_MAX_BYTES: usize = 64 * 1024;
const MAX_TUNNEL_LOG_MESSAGE_CHARS: usize = 200;
const RESTART_DIVIDER: &[u8] = b"\r\n--- Process restarted ---\r\n";
const REMOTE_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const REMOTE_SHUTDOWN_DRAIN_POLL: Duration = Duration::from_millis(10);
const HISTORY_WATERMARK_FILE: &str = ".history_watermark";
const MAX_USER_HISTORY_SEED_BYTES: u64 = 4 * 1024 * 1024;
/// Fallback delay before injecting a tab's `initial_command` if the shell does not emit `OSC 133;A`.
pub const DEFAULT_INITIAL_COMMAND_FALLBACK_DELAY: Duration = Duration::from_millis(600);
const MAX_CONCURRENT_ATTACHMENT_UPLOADS: usize = 4;
const ATTACHMENT_SEMAPHORE_TIMEOUT: Duration = Duration::from_secs(10);

/// Injectable factory spawning a persistent Cloudflare Quick Tunnel supervisor.
///
/// Production code defaults to [`dorat_tunnel::spawn_quick_tunnel`]; integration tests can
/// override it via [`ServerManager::new_with_tunnel_spawner`] or
/// [`ServerManager::set_tunnel_spawner`] to run 100% offline.
pub type TunnelSpawner = Arc<
    dyn Fn(Arc<dyn TunnelOrigin>, Arc<dyn Fn(TunnelEvent) + Send + Sync>) -> QuickTunnelHandle
        + Send
        + Sync,
>;

fn default_tunnel_spawner() -> TunnelSpawner {
    Arc::new(spawn_quick_tunnel)
}

/// Configuration options for starting `dorat server`.
#[derive(Debug, Clone)]
pub struct ServerOpts {
    pub config_path: PathBuf,
    pub state_dir: PathBuf,
    pub history_dir: PathBuf,
    /// Install SIGINT/SIGTERM/Ctrl-C handlers in `run_server`. Disable in unit tests.
    pub install_signal_handlers: bool,
    /// Enable `notify` file watching on `config.toml` with 200ms debounce.
    pub watch_config: bool,
    /// Bind remote HTTP/WS listener when `remote.enabled == true`.
    pub enable_remote_http: bool,
    /// Spawn a persistent Cloudflare Quick Tunnel when `remote.enabled == true`.
    pub enable_cloudflare_tunnel: bool,
    /// When `true`, `run_server` terminates any previous `dorat server` holding `state_dir`
    /// and waits for its IPC endpoint and configured remote HTTP port to release before binding.
    pub replace_existing: bool,
    /// When `true` alongside `replace_existing`, also terminates any other `dorat server`
    /// processes owned by the current user (preventing duplicate servers across drifted env dirs).
    pub replace_all_user_servers: bool,
    /// When `true`, new tabs seed per-tab `shell_history` from the host user's native shell
    /// history file and append post-watermark commands back on tab close/exit/shutdown.
    /// Defaults to `false` so automated tests never read or modify the host user's `$HOME`.
    pub user_history_sync: bool,
    /// Optional explicit user shell history file path overriding automatic shell path
    /// resolution (primarily for deterministic integration tests).
    pub user_history_override: Option<PathBuf>,
    /// Key-storage backend mode for scrollback encryption at rest (`[history] encrypt_scrollback`).
    /// Defaults to `KeyStoreMode::FileOnly` so tests never touch macOS Keychain or Windows DPAPI;
    /// production `dorat server` (`crates/dorat/src/main.rs`) sets `KeyStoreMode::Platform`.
    pub history_key_store: KeyStoreMode,
    /// Optional explicit directory for persisted paste/upload image attachments.
    /// Defaults to `None` (`<temp_dir>/dorat-paste`); tests MUST set an isolated directory.
    pub attachment_dir: Option<PathBuf>,
}

impl Default for ServerOpts {
    fn default() -> Self {
        Self {
            config_path: default_config_path(),
            state_dir: dorat_core::state_dir(),
            history_dir: dorat_core::ipc_path::history_dir(None),
            install_signal_handlers: true,
            watch_config: true,
            enable_remote_http: true,
            enable_cloudflare_tunnel: false,
            replace_existing: false,
            replace_all_user_servers: false,
            user_history_sync: false,
            user_history_override: None,
            history_key_store: KeyStoreMode::FileOnly,
            attachment_dir: None,
        }
    }
}

/// Snapshot of runtime server status returned to CLI status queries and clients.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServerStatus {
    pub pid: u32,
    pub version: String,
    pub vt_build_id: String,
    pub workspace_count: usize,
    pub tab_count: usize,
    pub local_clients: usize,
    pub remote_clients: usize,
    pub remote_enabled: bool,
    pub remote_listen_addr: Option<String>,
    pub conpty_fallback: bool,
    pub uptime_secs: u64,
}

impl ServerStatus {
    pub fn into_control_report(self) -> ServerControl {
        ServerControl::ServerStatusReport {
            pid: self.pid,
            version: self.version,
            vt_build_id: self.vt_build_id,
            workspace_count: self.workspace_count,
            tab_count: self.tab_count,
            local_clients: self.local_clients,
            remote_clients: self.remote_clients,
            remote_enabled: self.remote_enabled,
            remote_listen_addr: self.remote_listen_addr,
            conpty_fallback: self.conpty_fallback,
            uptime_secs: self.uptime_secs,
            remote_tunnel: RemoteTunnelState::Disabled,
            remote_tunnel_logs: Vec::new(),
        }
    }
}

struct ClientRecord {
    id: u64,
    is_local: bool,
    kind: ClientKind,
    hello_done: bool,
    vt_build_id: Option<String>,
    supports_snapshot: bool,
    supports_compression: bool,
    session_token: Option<String>,
    viewed_workspace_id: Option<WorkspaceId>,
    viewed_tab_id: Option<TabId>,
    focused: bool,
    last_focus_seq: u64,
    sender: ClientSender,
}

#[derive(Default)]
struct WatchFilterState {
    config_dir: PathBuf,
    config_dir_canon: Option<PathBuf>,
    config_file_name: Option<OsString>,
    theme_dirs: HashSet<PathBuf>,
    theme_files: HashSet<PathBuf>,
    abs_theme_parents: HashSet<PathBuf>,
    abs_theme_file_names: HashSet<OsString>,
}

impl WatchFilterState {
    fn is_relevant(&self, event: &Event) -> bool {
        if event.paths.is_empty() {
            return true;
        }
        event.paths.iter().any(|p| {
            // 1. config.toml, its parent directory, or a newly created themes/ dir beside it.
            if p == &self.config_dir
                || self.config_dir_canon.as_ref().is_some_and(|c| p == c)
                || self
                    .config_file_name
                    .as_ref()
                    .is_some_and(|fname| p.file_name().is_some_and(|n| n == fname))
                || (p.parent().is_some_and(|par| {
                    par == self.config_dir || self.config_dir_canon.as_deref() == Some(par)
                }) && p.file_name().is_some_and(|n| n == "themes"))
            {
                return true;
            }
            // 2. Directly watched external theme file (required on macOS kqueue for in-place edits).
            if self.theme_files.contains(p) {
                return true;
            }
            // 3. Standard/extra theme search directories (matches kqueue dir event & child file events).
            if self.theme_dirs.contains(p)
                || p.parent().is_some_and(|par| self.theme_dirs.contains(par))
            {
                return true;
            }
            // 4. Parent directory of an absolute-path external theme file (atomic rename / creation).
            if self.abs_theme_parents.contains(p) {
                return true;
            }
            if p.parent()
                .is_some_and(|par| self.abs_theme_parents.contains(par))
                && p.file_name()
                    .is_some_and(|n| self.abs_theme_file_names.contains(n))
            {
                return true;
            }
            false
        })
    }
}

struct ConfigWatcherHandle {
    watcher: RecommendedWatcher,
    watched_paths: HashSet<PathBuf>,
    filter: Arc<Mutex<WatchFilterState>>,
}

struct StatusWatchdogEntry {
    generation: u64,
    deadline: Instant,
    handle: tokio::task::AbortHandle,
}

enum StatusInputEvent {
    TitleChanged(String),
    ProgramStatus(ProgramStatusReport),
    SemanticPrompt(SemanticPromptEvent),
    ProgressReport(ProgressReportState, Option<u8>),
}

struct RunningTunnel {
    handle: QuickTunnelHandle,
    shutdown_tx: watch::Sender<bool>,
    shutting_down: Arc<AtomicBool>,
}

/// Central daemon coordinator managing all `TabSession`s, `WorkspaceStore`,
/// client connections, resize arbitration, side-effect routing, idle compression,
/// config hot-reload, remote HTTP handle, and persistent Cloudflare Quick Tunnel.
pub struct ServerManager {
    self_weak: Weak<ServerManager>,
    opts: ServerOpts,
    server_instance_id: String,
    started_at: Instant,
    local_hostname: Option<String>,
    config: Mutex<Config>,
    is_dark: AtomicBool,
    auth_guard: Arc<AuthGuard>,
    snapshot_budget: Arc<SnapshotBudget>,
    history_cipher_provider: Arc<HistoryCipherProvider>,
    history_writer: HistoryWriter,
    encryption_retry_active: AtomicBool,
    encryption_retry_initial_backoff: Mutex<Duration>,
    encryption_retry_notify: Arc<Notify>,
    closed_tabs: Mutex<ClosedLocalTabs>,
    reopen_lock: TokioMutex<()>,
    notification_router: Mutex<NotificationRouter>,
    attachment_store: Arc<AttachmentStore>,
    attachment_semaphore: Arc<Semaphore>,
    initial_command_fallback_delay: Mutex<Duration>,
    store: Mutex<WorkspaceStore>,
    active_workspace_id: Mutex<Option<WorkspaceId>>,
    state_version: AtomicU64,
    persisted_state_version: AtomicU64,
    state_save_lock: Mutex<()>,
    history_sync_lock: Mutex<()>,
    cleared_watermarks: Mutex<HashMap<TabId, (usize, Vec<u8>)>>,
    tabs: Mutex<HashMap<TabId, Arc<TabSession>>>,
    tab_consumers: Mutex<HashMap<TabId, tokio::task::AbortHandle>>,
    tab_status_watchdogs: Mutex<HashMap<TabId, StatusWatchdogEntry>>,
    next_watchdog_gen: AtomicU64,
    clients: Mutex<HashMap<u64, ClientRecord>>,
    next_client_id: AtomicU64,
    focus_seq: AtomicU64,
    remote_http: TokioMutex<Option<RemoteHttpHandle>>,
    remote_listen_addr: Mutex<Option<String>>,
    remote_tunnel: TokioMutex<Option<RunningTunnel>>,
    remote_tunnel_gen: AtomicU64,
    remote_tunnel_state: Mutex<RemoteTunnelState>,
    remote_tunnel_logs: Mutex<VecDeque<TunnelLogEntry>>,
    tunnel_spawner: Mutex<TunnelSpawner>,
    fixed_url_identity: Mutex<Option<FixedUrlIdentity>>,
    ntfy_publisher: Mutex<Arc<dyn NtfyPublisher>>,
    mqtt_publisher: Mutex<Option<Arc<dyn MqttPublisher>>>,
    ntfy_sync_config: Mutex<NtfySyncConfig>,
    ntfy_sync: Mutex<Option<NtfySyncHandle>>,
    config_watcher: Mutex<Option<ConfigWatcherHandle>>,
    shutdown_flag: AtomicBool,
    shutdown_notify: Arc<Notify>,
}

impl ServerManager {
    /// Creates and initializes a `ServerManager`, loading `config.toml` leniently,
    /// performing one-time migration from legacy `<state_dir>/workspaces.json` when needed,
    /// and restoring all persisted workspaces/tabs from `<history_dir>/state.json` as `Dormant`.
    pub fn new(opts: ServerOpts) -> Result<Arc<Self>, ServerError> {
        Self::new_with_tunnel_spawner(opts, default_tunnel_spawner())
    }

    /// Creates a `ServerManager` with a custom [`TunnelSpawner`] (for offline integration tests).
    pub fn new_with_tunnel_spawner(
        opts: ServerOpts,
        tunnel_spawner: TunnelSpawner,
    ) -> Result<Arc<Self>, ServerError> {
        std::fs::create_dir_all(&opts.state_dir)?;
        std::fs::create_dir_all(&opts.history_dir)?;

        let (cfg, warnings) = load_config_lenient(&opts.config_path);
        for w in &warnings {
            if w.key == "<syntax>" {
                tracing::warn!(key = %w.key, "config warning: TOML syntax error in config.toml");
            } else {
                tracing::warn!(key = %w.key, message = %w.message, "config warning");
            }
        }

        let auth_guard = Arc::new(AuthGuard::new(
            &cfg.remote.password,
            TrustedProxy::None,
            Vec::new(),
        ));

        let state_path = opts.history_dir.join("state.json");
        let legacy_path = opts.state_dir.join("workspaces.json");

        if !state_path.exists() && legacy_path.exists() {
            match WorkspaceStore::migrate_legacy_workspaces_json(&legacy_path, &state_path) {
                Ok(true) => {
                    tracing::info!(
                        from = %legacy_path.display(),
                        to = %state_path.display(),
                        "migrated legacy workspaces.json to state.json"
                    );
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        from = %legacy_path.display(),
                        "failed to migrate legacy workspaces.json; starting fresh"
                    );
                }
            }
        }

        let (store, active_workspace_id, is_fresh_initial, needs_initial_save) =
            if state_path.exists() {
                match WorkspaceStore::load_all_state(&state_path) {
                    Ok((mut loaded_store, loaded_active)) => {
                        if loaded_store.workspaces().is_empty() {
                            let ws = loaded_store.create_empty_workspace(
                                None,
                                Some(DEFAULT_WORKSPACE_COLOR.to_string()),
                                Some(DEFAULT_WORKSPACE_ICON_ID.to_string()),
                            );
                            (loaded_store, Some(ws.id), false, true)
                        } else {
                            let active = loaded_active
                                .filter(|id| loaded_store.workspace(id).is_some())
                                .or_else(|| {
                                    loaded_store.workspaces().first().map(|w| w.id.clone())
                                });
                            (loaded_store, active, false, false)
                        }
                    }
                    Err(e) => {
                        let backup = backup_corrupt_state_file(&state_path);
                        tracing::warn!(
                            error = %e,
                            path = %state_path.display(),
                            backup = ?backup,
                            "corrupt state.json backed up; initializing default workspace"
                        );
                        let (fresh_store, ws_id) = new_initial_workspace_store();
                        (fresh_store, Some(ws_id), true, true)
                    }
                }
            } else {
                // First launch with no state.json on disk: create 1 default workspace + 1 tab.
                let (fresh_store, ws_id) = new_initial_workspace_store();
                (fresh_store, Some(ws_id), true, true)
            };

        let restored_tabs: Vec<TabMeta> = store.tabs();
        let valid_tab_ids: HashSet<String> = restored_tabs.iter().map(|t| t.id.clone()).collect();
        let history_enabled = cfg.history.enabled;
        let history_encrypt = cfg.history.encrypt_scrollback;
        let screen_max_lines = cfg.history.screen_max_lines;
        let history_dir = opts.history_dir.clone();

        let history_cipher_provider = Arc::new(HistoryCipherProvider::new(HistoryKeyStore::new(
            opts.state_dir.clone(),
            opts.history_key_store,
        )));
        // Blueprint P1-1 + Audit P1-02: NEVER touch Keychain or create a keyfile when
        // encrypt_scrollback == false, and fail-closed (`EncryptionUnavailable`) without
        // downgrading to plaintext when encrypt_scrollback == true and key init fails.
        let initial_write_mode =
            resolve_history_write_mode(history_enabled, history_encrypt, &history_cipher_provider);

        let attachment_store = match &opts.attachment_dir {
            Some(dir) => Arc::new(AttachmentStore::new(dir.clone())?),
            None => Arc::new(AttachmentStore::with_default_dir()?),
        };
        if let Err(e) = attachment_store.prune_stale() {
            tracing::warn!(error = %e, "failed to prune stale paste attachments on startup");
        }

        let mgr = Arc::new_cyclic(|weak: &Weak<ServerManager>| {
            let weak_capture = Weak::clone(weak);
            let capture_fn: CaptureCallback = Arc::new(move |tab_id, max_lines, allow_alt| {
                let Some(mgr) = weak_capture.upgrade() else {
                    return CaptureOutcome::MissingOrClosed;
                };
                let Some(tab) = mgr.tab_session(tab_id) else {
                    return CaptureOutcome::MissingOrClosed;
                };
                let outcome = tab.capture_primary_checkpoint(max_lines, allow_alt);
                if matches!(outcome, CaptureOutcome::Captured(_)) {
                    // Sample foreground CWD during compaction (macOS proc_pidinfo; off-lock).
                    mgr.sample_tab_foreground_cwd(tab_id, false);
                }
                outcome
            });

            let weak_state = Weak::clone(weak);
            let state_save_fn: StateSaveCallback = Arc::new(move || {
                if let Some(mgr) = weak_state.upgrade() {
                    mgr.persist_state_now();
                }
            });

            let history_writer = HistoryWriter::spawn(
                history_dir,
                initial_write_mode,
                screen_max_lines,
                capture_fn,
                Some(state_save_fn),
            );

            Self {
                self_weak: Weak::clone(weak),
                opts,
                server_instance_id: generate_server_instance_id(),
                started_at: Instant::now(),
                local_hostname: detect_local_hostname(),
                config: Mutex::new(cfg),
                is_dark: AtomicBool::new(true),
                auth_guard,
                snapshot_budget: SnapshotBudget::new(MAX_GLOBAL_SNAPSHOT_BYTES),
                history_cipher_provider,
                history_writer,
                encryption_retry_active: AtomicBool::new(false),
                encryption_retry_initial_backoff: Mutex::new(Duration::from_secs(2)),
                encryption_retry_notify: Arc::new(Notify::new()),
                closed_tabs: Mutex::new(ClosedLocalTabs::new()),
                reopen_lock: TokioMutex::new(()),
                notification_router: Mutex::new(NotificationRouter::new()),
                attachment_store,
                attachment_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_ATTACHMENT_UPLOADS)),
                initial_command_fallback_delay: Mutex::new(DEFAULT_INITIAL_COMMAND_FALLBACK_DELAY),
                store: Mutex::new(store),
                active_workspace_id: Mutex::new(active_workspace_id),
                state_version: AtomicU64::new(if needs_initial_save { 1 } else { 0 }),
                persisted_state_version: AtomicU64::new(0),
                state_save_lock: Mutex::new(()),
                history_sync_lock: Mutex::new(()),
                cleared_watermarks: Mutex::new(HashMap::new()),
                tabs: Mutex::new(HashMap::new()),
                tab_consumers: Mutex::new(HashMap::new()),
                tab_status_watchdogs: Mutex::new(HashMap::new()),
                next_watchdog_gen: AtomicU64::new(0),
                clients: Mutex::new(HashMap::new()),
                next_client_id: AtomicU64::new(1),
                focus_seq: AtomicU64::new(1),
                remote_http: TokioMutex::new(None),
                remote_listen_addr: Mutex::new(None),
                remote_tunnel: TokioMutex::new(None),
                remote_tunnel_gen: AtomicU64::new(0),
                remote_tunnel_state: Mutex::new(RemoteTunnelState::Disabled),
                remote_tunnel_logs: Mutex::new(VecDeque::with_capacity(MAX_TUNNEL_LOG_ENTRIES)),
                tunnel_spawner: Mutex::new(tunnel_spawner),
                fixed_url_identity: Mutex::new(None),
                ntfy_publisher: Mutex::new(Arc::new(HttpsNtfyPublisher::default())),
                mqtt_publisher: Mutex::new(Some(Arc::new(Mqtt5TlsPublisher::default()))),
                ntfy_sync_config: Mutex::new(NtfySyncConfig::default()),
                ntfy_sync: Mutex::new(None),
                config_watcher: Mutex::new(None),
                shutdown_flag: AtomicBool::new(false),
                shutdown_notify: Arc::new(Notify::new()),
            }
        });

        if is_fresh_initial {
            for tab_meta in restored_tabs {
                let (cols, rows) = tab_meta.effective_size();
                let size = TabGridSize {
                    cols,
                    rows,
                    cell_w_px: DEFAULT_CELL_W_PX,
                    cell_h_px: DEFAULT_CELL_H_PX,
                };
                let cwd = tab_meta.cwd.as_deref().map(PathBuf::from);
                if let Err(e) = mgr.create_and_spawn_tab_session(&tab_meta.id, size, cwd, None) {
                    tracing::warn!(
                        tab_id = %tab_meta.id,
                        error = %e,
                        "failed to spawn initial default tab PTY on server startup"
                    );
                }
            }
        } else {
            // Cold-start recovery: restore all persisted tabs in silent `Dormant` state
            // (zero OS PTYs spawned until a client sends `AttachTab`).
            let cfg_snap = mgr.config();
            let vt_theme = mgr.resolve_vt_theme(&cfg_snap);
            let effective_sb = effective_scrollback_max_bytes(&cfg_snap);
            for tab_meta in restored_tabs {
                let (cols, rows) = tab_meta.effective_size();
                let size = TabGridSize {
                    cols,
                    rows,
                    cell_w_px: DEFAULT_CELL_W_PX,
                    cell_h_px: DEFAULT_CELL_H_PX,
                };
                let tab_history_dir = if cfg_snap.history.enabled && is_safe_tab_id(&tab_meta.id) {
                    Some(mgr.opts.history_dir.join(&tab_meta.id))
                } else {
                    None
                };
                match TabSession::new_dormant(
                    tab_meta.id.clone(),
                    size,
                    effective_sb,
                    cfg_snap.history.screen_max_lines,
                    &vt_theme,
                    tab_history_dir.as_deref(),
                    Some(mgr.history_writer.clone()),
                    Some(Arc::clone(&mgr.history_cipher_provider)),
                ) {
                    Ok(tab) => {
                        tab.apply_perception_config(
                            cfg_snap.high_output_threshold_bytes_per_sec,
                            cfg_snap.tasks.clone(),
                            cfg_snap.notifications.include_prompt_summary,
                        );
                        mgr.tabs
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(tab_meta.id, tab);
                    }
                    Err(e) => {
                        tracing::warn!(
                            tab_id = %tab_meta.id,
                            error = %e,
                            "failed to restore dormant tab VT session on server startup"
                        );
                    }
                }
            }
        }

        if needs_initial_save {
            mgr.persist_state_now();
        }
        mgr.history_writer.sweep_orphans_nowait(valid_tab_ids);
        if mgr.is_history_encryption_paused() {
            mgr.ensure_history_encryption_retry_task();
        }

        Ok(mgr)
    }

    /// Starts background daemon tasks: 30s idle scrollback compression, `notify` config watcher,
    /// and optional remote HTTP/WS listener.
    pub async fn start_background_services(self: &Arc<Self>) {
        self.start_background_services_with_port_wait(false).await;
    }

    /// Starts background daemon tasks; when `wait_for_replaced_port` is `true` (only when a
    /// previous `dorat server` was actually replaced), briefly awaits release of the configured
    /// loopback remote HTTP port asynchronously without ever blocking local IPC startup.
    pub(crate) async fn start_background_services_with_port_wait(
        self: &Arc<Self>,
        wait_for_replaced_port: bool,
    ) {
        if self.is_shutting_down() {
            return;
        }
        // 1. Periodic idle scrollback compression loop.
        let mgr_compress = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = mgr_compress.shutdown_notified() => break,
                    _ = interval.tick() => {
                        mgr_compress.compress_idle_tabs(IDLE_COMPRESS_AFTER);
                    }
                }
            }
        });

        // 2. Config file watcher (200ms debounce).
        if self.opts.watch_config
            && let Err(e) = self.start_config_watcher()
        {
            tracing::warn!(error = %e, "failed to start config.toml hot-reload watcher");
        }

        // 3. If we replaced a previous `dorat server`, wait briefly for its loopback remote port
        //    to finish releasing in the background BEFORE binding remote HTTP.
        if wait_for_replaced_port && self.opts.enable_remote_http && !self.is_shutting_down() {
            crate::ipc::wait_for_remote_port_released(
                &self.opts.config_path,
                Duration::from_secs(2),
            )
            .await;
        }

        // 4. Remote HTTP/WS server binding and/or persistent Cloudflare Quick Tunnel.
        self.start_remote_services().await;

        // 5. If scrollback encryption started in fail-closed paused mode, ensure backoff retry runs.
        if self.is_history_encryption_paused() {
            self.ensure_history_encryption_retry_task();
        }
    }

    /// Replaces the tunnel spawner callback (used by offline integration tests).
    pub fn set_tunnel_spawner(&self, spawner: TunnelSpawner) {
        *self
            .tunnel_spawner
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = spawner;
    }

    /// Starts configured remote services (local HTTP/WS listener and/or persistent
    /// Cloudflare Quick Tunnel) with fail-closed password initialization.
    pub async fn start_remote_services(self: &Arc<Self>) {
        if self.is_shutting_down() {
            return;
        }
        let mut cfg = self.config();
        if !cfg.remote.enabled {
            return;
        }

        match ensure_and_validate_remote_password(&self.opts.config_path, &mut cfg) {
            Ok(populated) => {
                if populated {
                    let mut guard = self.config.lock().unwrap_or_else(|e| e.into_inner());
                    guard.remote.password = cfg.remote.password.clone();
                }
                self.auth_guard
                    .update_proxy_policy(TrustedProxy::None, Vec::new());
                if populated || !self.auth_guard.has_valid_password() {
                    self.auth_guard.update_password(&cfg.remote.password);
                }

                if self.opts.enable_remote_http && self.remote_http.lock().await.is_none() {
                    self.rebind_remote_http(&cfg.remote).await;
                }
                if let Err(err) = self.ensure_fixed_url_identity() {
                    tracing::warn!(error = %err, "failed to load or create fixed URL identity");
                    self.append_tunnel_log(TunnelLogEntry {
                        timestamp_secs: unix_now_secs(),
                        level: TunnelLogLevel::Warn,
                        message: format!("Fixed URL identity error: {err}"),
                    });
                }
                if self.opts.enable_cloudflare_tunnel {
                    self.ensure_remote_tunnel_running().await;
                } else {
                    self.set_remote_tunnel_state(RemoteTunnelState::Disabled, true);
                }
            }
            Err(err_msg) => {
                self.fail_closed_remote_services(err_msg).await;
            }
        }
    }

    /// Starts the `notify` watcher on `config.toml`, its parent directory, and any external
    /// theme directories/files resolved by the active configuration, with 200ms debounce.
    ///
    /// Watches both parent directories (to catch atomic temp-file renames and creation) and
    /// target files directly (required on macOS `kqueue` for in-place writes).
    pub fn start_config_watcher(self: &Arc<Self>) -> Result<(), ServerError> {
        let config_path = self.opts.config_path.clone();
        let watch_dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        if let Err(e) = std::fs::create_dir_all(&watch_dir) {
            tracing::debug!(error = %e, dir = %watch_dir.display(), "could not create config dir for watcher");
            return Err(ServerError::Io(e));
        }

        let filter = Arc::new(Mutex::new(WatchFilterState {
            config_dir: watch_dir.clone(),
            config_dir_canon: std::fs::canonicalize(&watch_dir).ok(),
            config_file_name: config_path.file_name().map(|n| n.to_os_string()),
            ..WatchFilterState::default()
        }));
        let filter_cb = Arc::clone(&filter);
        let (tx, mut rx) = mpsc::unbounded_channel::<()>();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            let relevant = filter_cb
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_relevant(&event);
            if relevant {
                let _ = tx.send(());
            }
        })
        .map_err(|e| ServerError::Io(io::Error::other(e.to_string())))?;

        watcher
            .watch(&watch_dir, RecursiveMode::NonRecursive)
            .map_err(|e| ServerError::Io(io::Error::other(e.to_string())))?;

        let mut watched_paths = HashSet::new();
        watched_paths.insert(watch_dir);

        *self
            .config_watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ConfigWatcherHandle {
            watcher,
            watched_paths,
            filter,
        });

        let initial_cfg = self.config();
        self.sync_config_watches(&initial_cfg, false);

        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = mgr.shutdown_notified() => break,
                    maybe = rx.recv() => {
                        if maybe.is_none() {
                            break;
                        }
                        // 200ms trailing debounce to coalesce editor write+rename bursts.
                        loop {
                            tokio::select! {
                                _ = mgr.shutdown_notified() => return,
                                _ = tokio::time::sleep(CONFIG_RELOAD_DEBOUNCE) => break,
                                more = rx.recv() => {
                                    if more.is_none() {
                                        return;
                                    }
                                }
                            }
                        }
                        mgr.reload_config().await;
                        // Re-attach direct file watches (config.toml + external theme files)
                        // in case an editor atomically replaced files with new inodes, and
                        // synchronize theme directories if config.toml switched themes.
                        let active_cfg = mgr.config();
                        mgr.sync_config_watches(&active_cfg, true);
                    }
                }
            }
        });

        Ok(())
    }

    fn sync_config_watches(&self, cfg: &Config, reattach_direct_files: bool) {
        let mut watcher_guard = self
            .config_watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(handle) = watcher_guard.as_mut() else {
            return;
        };

        let config_path = &self.opts.config_path;
        let config_dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        let extra_dirs = self.theme_extra_dirs();
        let theme_targets = resolve_theme_watch_targets(&cfg.theme, &extra_dirs);

        let mut desired_dirs: HashSet<PathBuf> = HashSet::new();
        desired_dirs.insert(config_dir.clone());
        for d in &theme_targets.search_dirs {
            desired_dirs.insert(d.clone());
        }
        for d in &theme_targets.absolute_file_parents {
            desired_dirs.insert(d.clone());
        }

        let mut desired_files: HashSet<PathBuf> = HashSet::new();
        if config_path.is_file() {
            desired_files.insert(config_path.clone());
        }
        for f in &theme_targets.theme_files {
            if f.is_file() {
                desired_files.insert(f.clone());
            }
        }

        let mut desired_all: HashSet<PathBuf> = HashSet::new();
        desired_all.extend(desired_dirs.iter().cloned());
        desired_all.extend(desired_files.iter().cloned());

        {
            let mut filter = handle.filter.lock().unwrap_or_else(|e| e.into_inner());
            filter.config_dir = config_dir.clone();
            filter.config_dir_canon = std::fs::canonicalize(&config_dir).ok();
            filter.config_file_name = config_path.file_name().map(|n| n.to_os_string());

            filter.theme_dirs.clear();
            for d in &theme_targets.search_dirs {
                filter.theme_dirs.insert(d.clone());
                if let Ok(c) = std::fs::canonicalize(d) {
                    filter.theme_dirs.insert(c);
                }
            }

            filter.theme_files.clear();
            for f in &theme_targets.theme_files {
                filter.theme_files.insert(f.clone());
                if let Ok(c) = std::fs::canonicalize(f) {
                    filter.theme_files.insert(c);
                }
            }

            filter.abs_theme_parents.clear();
            for d in &theme_targets.absolute_file_parents {
                filter.abs_theme_parents.insert(d.clone());
                if let Ok(c) = std::fs::canonicalize(d) {
                    filter.abs_theme_parents.insert(c);
                }
            }

            filter.abs_theme_file_names = theme_targets.absolute_file_names.into_iter().collect();
        }

        let to_remove: Vec<PathBuf> = handle
            .watched_paths
            .iter()
            .filter(|p| !desired_all.contains(*p))
            .cloned()
            .collect();
        for path in to_remove {
            let _ = handle.watcher.unwatch(&path);
            handle.watched_paths.remove(&path);
        }

        for dir in &desired_dirs {
            if !handle.watched_paths.contains(dir) {
                match handle.watcher.watch(dir, RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        handle.watched_paths.insert(dir.clone());
                    }
                    Err(e) => {
                        tracing::debug!(dir = %dir.display(), error = %e, "could not watch theme/config directory");
                    }
                }
            }
        }

        for file in &desired_files {
            if reattach_direct_files && handle.watched_paths.contains(file) {
                let _ = handle.watcher.unwatch(file);
                handle.watched_paths.remove(file);
            }
            if !handle.watched_paths.contains(file) {
                match handle.watcher.watch(file, RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        handle.watched_paths.insert(file.clone());
                    }
                    Err(e) => {
                        tracing::debug!(file = %file.display(), error = %e, "could not watch theme/config file");
                    }
                }
            }
        }
    }

    /// Hot-reloads `config.toml`, updating all terminal themes, password/auth guard
    /// (kicking existing remote WS connections on password rotation or remote disable),
    /// rebinding `RemoteHttpHandle` when listener settings change, and managing the
    /// persistent Cloudflare Quick Tunnel with fail-closed password initialization.
    pub async fn reload_config(self: &Arc<Self>) {
        if self.is_shutting_down() {
            return;
        }
        let (mut new_cfg, warnings) = load_config_lenient(&self.opts.config_path);
        let has_fatal_parse_error = warnings
            .iter()
            .any(|w| w.key == "<syntax>" || w.key == "<file>");
        for w in &warnings {
            if w.key == "<syntax>" {
                tracing::warn!(
                    key = %w.key,
                    "config reload warning: TOML syntax error in config.toml"
                );
            } else {
                tracing::warn!(key = %w.key, message = %w.message, "config reload warning");
            }
        }
        if has_fatal_parse_error {
            tracing::warn!("skipping hot-reload while config.toml has syntax/read errors");
            return;
        }

        // CRITICAL FAIL-CLOSED ORDERING: BEFORE updating shared `self.config` or
        // `self.auth_guard`, if `new_cfg.remote.enabled == true`, ensure password is
        // populated on disk and passes strength validation. On ANY error, tear down
        // local HTTP & tunnel, clear AuthGuard, kick remote clients, and surface Error.
        let mut password_auto_populated = false;
        if new_cfg.remote.enabled {
            match ensure_and_validate_remote_password(&self.opts.config_path, &mut new_cfg) {
                Ok(populated) => {
                    password_auto_populated = populated;
                }
                Err(err_msg) => {
                    self.fail_closed_remote_services(err_msg).await;
                    return;
                }
            }
        }

        let old_cfg = {
            let mut guard = self.config.lock().unwrap_or_else(|e| e.into_inner());
            let prev = guard.clone();
            *guard = new_cfg.clone();
            prev
        };

        // 1. Update theme colors, effective scrollback byte budget, dynamic `screen_max_lines`,
        //    and `HistoryWriter` settings across all authoritative terminals.
        let old_web_theme = self.resolve_web_theme(&old_cfg);
        let new_web_theme = self.resolve_web_theme(&new_cfg);
        let vt_theme = self.resolve_vt_theme(&new_cfg);
        let effective_sb = effective_scrollback_max_bytes(&new_cfg);
        let tabs: Vec<Arc<TabSession>> = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let live_tab_ids: Vec<TabId> = tabs.iter().map(|t| t.id().to_string()).collect();
        for tab in &tabs {
            if old_cfg.history.enabled && !new_cfg.history.enabled {
                tab.discard_pending_history();
            }
            tab.apply_perception_config(
                new_cfg.high_output_threshold_bytes_per_sec,
                new_cfg.tasks.clone(),
                new_cfg.notifications.include_prompt_summary,
            );
            if let Err(e) =
                tab.apply_config_update(&vt_theme, effective_sb, new_cfg.history.screen_max_lines)
            {
                tracing::debug!(tab_id = %tab.id(), error = %e, "failed to apply theme update to tab");
            }
        }
        self.notification_router
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_policy_changed(&new_cfg.notifications);

        // Track 5 + Audit P1-02: resolve/cache write mode BEFORE issuing HistoryCtrlCmd::UpdateConfig.
        // Never touch KeyStore when encrypt_scrollback == false, never delete the master key when
        // flipping true -> false, and fail-closed (`EncryptionUnavailable`) when key init fails.
        let was_writing_enabled = self.history_writer.is_enabled();
        let was_encryption_paused = self.history_writer.is_encryption_paused();
        let next_write_mode = resolve_history_write_mode(
            new_cfg.history.enabled,
            new_cfg.history.encrypt_scrollback,
            &self.history_cipher_provider,
        );
        let now_encryption_paused = next_write_mode.is_encryption_paused();
        let encryption_just_enabled = matches!(next_write_mode, crate::history::HistoryWriteMode::Encrypted(_))
            && (!old_cfg.history.encrypt_scrollback || !was_writing_enabled);
        let writing_just_enabled = !was_writing_enabled && next_write_mode.is_writing_enabled();
        self.history_writer.update_config(
            next_write_mode,
            new_cfg.history.screen_max_lines,
            live_tab_ids,
        );
        if writing_just_enabled || encryption_just_enabled {
            self.history_writer.flush().await;
        }
        if was_encryption_paused != now_encryption_paused {
            self.broadcast_history_encryption_status(now_encryption_paused);
        }
        if now_encryption_paused {
            self.ensure_history_encryption_retry_task();
        }

        // 2. Keep local HTTP proxy policy locked to None (127.0.0.1 loopback only).
        self.auth_guard
            .update_proxy_policy(TrustedProxy::None, Vec::new());

        // 3. Synchronize AuthGuard, local HTTP/WS listener, and persistent Cloudflare Quick Tunnel.
        let password_changed = new_cfg.remote.password != old_cfg.remote.password;
        if !new_cfg.remote.enabled {
            let remote_disabled = old_cfg.remote.enabled && !new_cfg.remote.enabled;
            if remote_disabled {
                let notified = self.notify_remote_clients_shutdown("remote_disabled");
                if notified > 0 || self.remote_client_count() > 0 {
                    self.wait_remote_clients_drain(REMOTE_SHUTDOWN_DRAIN_TIMEOUT)
                        .await;
                }
                self.auth_guard.update_password("");
                let kicked = self.kick_remote_clients(None);
                tracing::info!(
                    notified,
                    kicked,
                    "remote access disabled; notified remote clients, cleared auth, and stopped remote access"
                );
            } else if password_changed {
                self.auth_guard.update_password(&new_cfg.remote.password);
                let kicked = self.kick_remote_clients(None);
                tracing::info!(
                    kicked,
                    "updated remote auth password and disconnected remote clients"
                );
            }
            if self.opts.enable_remote_http || remote_disabled {
                self.stop_remote_http().await;
            }
            self.stop_remote_tunnel().await;
            self.set_remote_tunnel_state(RemoteTunnelState::Disabled, true);
        } else {
            if password_changed
                || password_auto_populated
                || !self.auth_guard.has_valid_password()
            {
                self.auth_guard.update_password(&new_cfg.remote.password);
                if password_changed || password_auto_populated {
                    let kicked = self.kick_remote_clients(None);
                    tracing::info!(
                        kicked,
                        password_changed,
                        password_auto_populated,
                        "updated remote auth policy and disconnected remote clients"
                    );
                }
            }

            let listener_changed = new_cfg.remote.enabled != old_cfg.remote.enabled
                || new_cfg.remote.port != old_cfg.remote.port;
            if self.opts.enable_remote_http {
                let need_rebind = listener_changed || self.remote_http.lock().await.is_none();
                if need_rebind {
                    self.rebind_remote_http(&new_cfg.remote).await;
                }
            }

            // NEVER restart an already-running tunnel when only password or local port changes.
            if let Err(err) = self.ensure_fixed_url_identity() {
                tracing::warn!(error = %err, "failed to load or create fixed URL identity");
                self.append_tunnel_log(TunnelLogEntry {
                    timestamp_secs: unix_now_secs(),
                    level: TunnelLogLevel::Warn,
                    message: format!("Fixed URL identity error: {err}"),
                });
            }
            if self.opts.enable_cloudflare_tunnel {
                self.ensure_remote_tunnel_running().await;
            } else {
                self.set_remote_tunnel_state(RemoteTunnelState::Disabled, true);
            }
        }

        // 4. Broadcast web theme & host-authoritative config changes after auth/session
        //    revocation so kicked clients never receive stale post-rotation control frames,
        //    then sync external theme watches.
        if old_web_theme != new_web_theme {
            self.broadcast_control(&ServerControl::ThemeChanged {
                theme: new_web_theme,
            });
        }
        let old_host_cfg = self.current_remote_host_config(&old_cfg);
        let new_host_cfg = self.current_remote_host_config(&new_cfg);
        if old_host_cfg != new_host_cfg {
            self.broadcast_control(&ServerControl::HostConfigChanged {
                config: new_host_cfg,
            });
        }
        self.sync_config_watches(&new_cfg, false);
    }

    async fn stop_remote_http(&self) {
        let mut guard = self.remote_http.lock().await;
        if let Some(old) = guard.take() {
            old.mark_shutting_down();
            old.shutdown();
        }
        *self
            .remote_listen_addr
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    async fn stop_remote_tunnel(&self) {
        self.stop_ntfy_sync();
        self.remote_tunnel_gen.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.remote_tunnel.lock().await;
        if let Some(running) = guard.take() {
            running.shutting_down.store(true, Ordering::Release);
            let _ = running.shutdown_tx.send(true);
            running.handle.shutdown().await;
        }
    }

    fn stop_ntfy_sync(&self) {
        let mut guard = self.ntfy_sync.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut handle) = guard.take() {
            handle.stop();
        }
    }

    /// Overrides the `ntfy` publisher used for dynamic fixed-URL announcements (for tests).
    pub fn set_ntfy_publisher(&self, publisher: Arc<dyn NtfyPublisher>) {
        *self
            .ntfy_publisher
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = publisher;
        self.stop_ntfy_sync();
        let state = self
            .remote_tunnel_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.sync_ntfy_for_state(&state);
    }

    /// Overrides the backup EMQX MQTT5 publisher used for dynamic fixed-URL announcements (for tests).
    pub fn set_mqtt_publisher(&self, publisher: Option<Arc<dyn MqttPublisher>>) {
        *self
            .mqtt_publisher
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = publisher;
        self.stop_ntfy_sync();
        let state = self
            .remote_tunnel_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.sync_ntfy_for_state(&state);
    }

    /// Overrides the `ntfy` sync timing/base URL configuration (for tests).
    pub fn set_ntfy_sync_config(&self, cfg: NtfySyncConfig) {
        *self
            .ntfy_sync_config
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = cfg;
        self.stop_ntfy_sync();
        let state = self
            .remote_tunnel_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.sync_ntfy_for_state(&state);
    }

    /// Returns the currently loaded [`FixedUrlIdentity`], if initialized.
    pub fn fixed_url_identity(&self) -> Option<FixedUrlIdentity> {
        self.fixed_url_identity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the permanent LiveCodes bootstrap URL if the identity has been initialized.
    pub fn fixed_url(&self) -> Option<String> {
        self.fixed_url_identity().map(|id| id.livecodes_url())
    }

    /// Loads or creates the device's permanent [`FixedUrlIdentity`] inside `self.opts.state_dir`.
    pub fn ensure_fixed_url_identity(&self) -> Result<FixedUrlIdentity, String> {
        {
            let guard = self
                .fixed_url_identity
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref existing) = *guard {
                return Ok(existing.clone());
            }
        }
        let identity = load_or_create_fixed_url_identity(&self.opts.state_dir)
            .map_err(|e| sanitize_tunnel_log_message(&e.to_string()))?;
        let mut guard = self
            .fixed_url_identity
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(identity.clone());
        Ok(identity)
    }

    fn sync_ntfy_for_state(&self, state: &RemoteTunnelState) {
        if self.is_shutting_down() {
            self.stop_ntfy_sync();
            return;
        }
        match state {
            RemoteTunnelState::Connected {
                provider,
                public_url,
                ..
            } => {
                let target = NtfySyncTarget {
                    public_url: public_url.clone(),
                    provider: provider
                        .map(|p| p.display_name())
                        .unwrap_or("unknown")
                        .to_string(),
                };
                let guard = self.ntfy_sync.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref handle) = *guard {
                    handle.update_target(Some(target));
                    return;
                }
                drop(guard);

                let identity = match self.ensure_fixed_url_identity() {
                    Ok(id) => id,
                    Err(err) => {
                        tracing::warn!(error = %err, "cannot start ntfy sync: fixed URL identity unavailable");
                        self.append_tunnel_log(TunnelLogEntry {
                            timestamp_secs: unix_now_secs(),
                            level: TunnelLogLevel::Warn,
                            message: format!("Fixed URL identity error: {err}"),
                        });
                        return;
                    }
                };
                let publisher = self
                    .ntfy_publisher
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let mqtt_publisher = self
                    .mqtt_publisher
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let sync_cfg = self
                    .ntfy_sync_config
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let weak_mgr = Weak::clone(&self.self_weak);
                let on_log: Arc<dyn Fn(TunnelLogEntry) + Send + Sync> = Arc::new(move |entry| {
                    if let Some(mgr) = weak_mgr.upgrade() {
                        mgr.append_tunnel_log(entry);
                    }
                });
                let Ok(rt) = tokio::runtime::Handle::try_current() else {
                    tracing::debug!("skipping ntfy sync spawn outside Tokio runtime");
                    return;
                };
                let _enter = rt.enter();
                let handle = NtfySyncHandle::spawn_with_backup(
                    identity,
                    publisher,
                    mqtt_publisher,
                    sync_cfg,
                    on_log,
                );
                handle.update_target(Some(target));
                let mut guard = self.ntfy_sync.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(handle);
            }
            RemoteTunnelState::Disabled => {
                self.stop_ntfy_sync();
            }
            RemoteTunnelState::Connecting { .. }
            | RemoteTunnelState::Reconnecting { .. }
            | RemoteTunnelState::Error { .. } => {
                let guard = self.ntfy_sync.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref handle) = *guard {
                    handle.update_target(None);
                }
            }
        }
    }

    fn append_tunnel_log(&self, entry: TunnelLogEntry) {
        let logs = {
            let mut logs_guard = self
                .remote_tunnel_logs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            push_tunnel_log_entry(&mut logs_guard, entry);
            logs_guard.iter().cloned().collect::<Vec<_>>()
        };
        let (state, _) = self.remote_tunnel_snapshot();
        self.broadcast_remote_tunnel_status(&state, &logs);
    }

    async fn ensure_remote_tunnel_running(self: &Arc<Self>) {
        if !self.opts.enable_cloudflare_tunnel || self.is_shutting_down() {
            return;
        }
        let mut guard = self.remote_tunnel.lock().await;
        if self.is_shutting_down() || guard.is_some() {
            return;
        }

        let tunnel_gen = self.remote_tunnel_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let shutting_down = Arc::new(AtomicBool::new(false));
        let origin: Arc<dyn TunnelOrigin> = Arc::new(ServerTunnelOrigin::new(
            Arc::clone(self),
            shutdown_rx,
            Arc::clone(&shutting_down),
        ));

        let weak_mgr = Weak::clone(&self.self_weak);
        let on_event: Arc<dyn Fn(TunnelEvent) + Send + Sync> = Arc::new(move |event| {
            if let Some(mgr) = weak_mgr.upgrade()
                && mgr.remote_tunnel_gen.load(Ordering::Acquire) == tunnel_gen
            {
                mgr.apply_tunnel_event(event);
            }
        });

        let spawner = self
            .tunnel_spawner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let handle = spawner(origin, on_event);
        *guard = Some(RunningTunnel {
            handle,
            shutdown_tx,
            shutting_down,
        });
    }

    async fn fail_closed_remote_services(&self, err_msg: String) {
        let clean_msg = sanitize_tunnel_log_message(&err_msg);
        self.auth_guard.update_password("");
        let kicked = self.kick_remote_clients(None);
        self.stop_remote_http().await;
        self.stop_remote_tunnel().await;

        let new_state = RemoteTunnelState::Error {
            message: clean_msg.clone(),
            retry_in_secs: None,
        };
        {
            let mut state_guard = self
                .remote_tunnel_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *state_guard = new_state.clone();
        }
        let logs = {
            let mut logs_guard = self
                .remote_tunnel_logs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            push_tunnel_log_entry(
                &mut logs_guard,
                TunnelLogEntry {
                    timestamp_secs: unix_now_secs(),
                    level: TunnelLogLevel::Error,
                    message: clean_msg.clone(),
                },
            );
            logs_guard.iter().cloned().collect::<Vec<_>>()
        };

        tracing::warn!(
            kicked,
            error = %clean_msg,
            "remote services failed closed due to invalid or unpersisted password"
        );
        self.broadcast_remote_tunnel_status(&new_state, &logs);
    }

    fn set_remote_tunnel_state(&self, new_state: RemoteTunnelState, broadcast: bool) {
        let changed = {
            let mut guard = self
                .remote_tunnel_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *guard != new_state {
                *guard = new_state.clone();
                true
            } else {
                false
            }
        };
        if changed {
            self.sync_ntfy_for_state(&new_state);
            if broadcast {
                let logs: Vec<TunnelLogEntry> = self
                    .remote_tunnel_logs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .cloned()
                    .collect();
                self.broadcast_remote_tunnel_status(&new_state, &logs);
            }
        }
    }

    fn current_tunnel_rtt_ms(&self) -> Option<u32> {
        self.remote_tunnel
            .try_lock()
            .ok()
            .and_then(|g| g.as_ref().and_then(|r| r.handle.current_rtt_ms()))
    }

    /// Returns a snapshot of the current `RemoteTunnelState` (injecting live QUIC RTT when
    /// connected) and the sanitized tunnel log ring (capped at `MAX_TUNNEL_LOG_ENTRIES`).
    pub fn remote_tunnel_snapshot(&self) -> (RemoteTunnelState, Vec<TunnelLogEntry>) {
        let mut state = self
            .remote_tunnel_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let RemoteTunnelState::Connected { rtt_ms, .. } = &mut state
            && let Some(live) = self.current_tunnel_rtt_ms()
        {
            *rtt_ms = Some(live);
        }
        let logs: Vec<TunnelLogEntry> = self
            .remote_tunnel_logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        (state, logs)
    }

    /// Applies a discrete [`TunnelEvent`] from the Cloudflare Quick Tunnel supervisor,
    /// updating state / the 40-entry sanitized log ring and broadcasting
    /// `ServerControl::RemoteTunnelStatus` strictly to local clients (`is_local == true`).
    pub fn apply_tunnel_event(&self, event: TunnelEvent) {
        match event {
            TunnelEvent::StateChanged(new_state) => {
                self.set_remote_tunnel_state(new_state, true);
            }
            TunnelEvent::Log(entry) => {
                self.append_tunnel_log(entry);
            }
        }
    }

    /// Triggers an immediate retry on the active Cloudflare Quick Tunnel supervisor, or
    /// attempts fresh remote startup/reload if the server previously failed closed.
    pub async fn trigger_remote_tunnel_retry(self: &Arc<Self>) {
        if self.is_shutting_down() {
            return;
        }
        {
            let guard = self.remote_tunnel.lock().await;
            if let Some(ref running) = *guard {
                running.handle.trigger_retry();
                return;
            }
        }
        if self.opts.config_path.exists() {
            self.reload_config().await;
        } else {
            self.start_remote_services().await;
        }
    }

    /// Rebinds (or shuts down) the remote HTTP/WS listener according to `cfg`.
    pub async fn rebind_remote_http(self: &Arc<Self>, cfg: &RemoteConfig) {
        let mut guard = self.remote_http.lock().await;
        if let Some(old) = guard.take() {
            old.mark_shutting_down();
            old.shutdown();
        }
        *self
            .remote_listen_addr
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        if !cfg.enabled {
            return;
        }

        match spawn_remote_http(cfg, Arc::clone(self)).await {
            Ok(handle) => {
                let addr = handle.listen_addr().to_string();
                *self
                    .remote_listen_addr
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(addr.clone());
                tracing::info!(listen_addr = %addr, "remote HTTP/WS listener started");
                *guard = Some(handle);
            }
            Err(e) => {
                tracing::warn!(error = %e, "remote HTTP/WS listener not started");
            }
        }
    }

    /// Runs one bounded incremental scrollback compression pass on idle unfocused tabs.
    pub fn compress_idle_tabs(&self, idle_threshold: Duration) -> usize {
        let tabs: Vec<Arc<TabSession>> = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let mut compressed = 0;
        for tab in tabs {
            if tab.compress_if_idle(idle_threshold) {
                compressed += 1;
            }
        }
        compressed
    }

    pub fn server_instance_id(&self) -> &str {
        &self.server_instance_id
    }

    pub fn auth_guard(&self) -> &Arc<AuthGuard> {
        &self.auth_guard
    }

    pub fn snapshot_budget(&self) -> &Arc<SnapshotBudget> {
        &self.snapshot_budget
    }

    pub fn config(&self) -> Config {
        self.config.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn state_dir(&self) -> &Path {
        &self.opts.state_dir
    }

    pub fn history_dir(&self) -> &Path {
        &self.opts.history_dir
    }

    pub fn state_path(&self) -> PathBuf {
        self.opts.history_dir.join("state.json")
    }

    pub fn workspaces_path(&self) -> PathBuf {
        self.opts.state_dir.join("workspaces.json")
    }

    pub fn active_workspace_id(&self) -> Option<WorkspaceId> {
        let candidate = self
            .active_workspace_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        candidate
            .filter(|id| store.workspace(id).is_some())
            .or_else(|| store.workspaces().first().map(|w| w.id.clone()))
    }

    /// Flushes all pending coalesced WAL batches and debounced `state.json` writes to disk
    /// without running shutdown compaction.
    pub async fn flush_history(&self) {
        self.history_writer.flush().await;
        self.persist_state_now();
    }

    /// Triggers an explicit compaction pass on a single tab (flushing pending WAL first).
    pub async fn compact_tab_now(&self, tab_id: &str, allow_alt_screen: bool) -> bool {
        self.history_writer
            .compact_tab(tab_id, allow_alt_screen)
            .await
    }

    pub fn tab_session(&self, tab_id: &str) -> Option<Arc<TabSession>> {
        self.tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(tab_id)
            .cloned()
    }

    /// Returns the number of recently closed local tabs currently held in memory.
    pub fn closed_tab_count(&self) -> usize {
        self.closed_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Returns `true` when `history.encrypt_scrollback` is enabled but disk history writing is
    /// currently paused fail-closed because the encryption key store could not be initialized.
    pub fn is_history_encryption_paused(&self) -> bool {
        self.history_writer.is_encryption_paused()
    }

    /// Switches the key-store mode in-process (used in integration tests to verify live
    /// recovery from key store outage without restarting the server).
    #[doc(hidden)]
    pub fn set_history_key_store_mode_for_test(&self, mode: KeyStoreMode) {
        self.history_cipher_provider.set_key_store_mode(mode);
    }

    /// Overrides the initial exponential backoff interval for the background key-recovery task
    /// and nudges any waiting sleeper so deterministic tests do not wait for the default 2s delay.
    #[doc(hidden)]
    pub fn set_history_encryption_retry_backoff_for_test(&self, initial: Duration) {
        *self
            .encryption_retry_initial_backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = initial.max(Duration::from_millis(5));
        self.encryption_retry_notify.notify_waiters();
    }

    /// Spawns at most one background exponential-backoff retry task while scrollback encryption
    /// persistence is fail-closed paused (P2-5). Stops automatically once key initialization
    /// succeeds, config disables encryption, or the server shuts down.
    fn ensure_history_encryption_retry_task(&self) {
        if self.is_shutting_down() || !self.is_history_encryption_paused() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(mgr) = self.self_weak.upgrade() else {
            return;
        };
        if self
            .encryption_retry_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        handle.spawn(async move {
            struct ActiveGuard(Weak<ServerManager>);
            impl Drop for ActiveGuard {
                fn drop(&mut self) {
                    if let Some(m) = self.0.upgrade() {
                        m.encryption_retry_active.store(false, Ordering::Release);
                    }
                }
            }
            let _guard = ActiveGuard(Arc::downgrade(&mgr));

            let mut backoff = *mgr
                .encryption_retry_initial_backoff
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut max_backoff = Duration::from_secs(30).max(backoff);

            loop {
                tokio::select! {
                    _ = mgr.shutdown_notified() => break,
                    _ = mgr.encryption_retry_notify.notified() => {
                        backoff = *mgr
                            .encryption_retry_initial_backoff
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        max_backoff = Duration::from_secs(30).max(backoff);
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
                if mgr.is_shutting_down() || !mgr.is_history_encryption_paused() {
                    break;
                }
                let cfg_snap = mgr.config();
                if !cfg_snap.history.enabled || !cfg_snap.history.encrypt_scrollback {
                    break;
                }

                let provider = Arc::clone(&mgr.history_cipher_provider);
                let res = tokio::task::spawn_blocking(move || provider.get_or_create()).await;
                match res {
                    Ok(Ok(cipher)) => {
                        if mgr.is_shutting_down() {
                            break;
                        }
                        let latest_cfg = mgr.config();
                        if !latest_cfg.history.enabled
                            || !latest_cfg.history.encrypt_scrollback
                            || !mgr.is_history_encryption_paused()
                        {
                            break;
                        }
                        let live_tab_ids: Vec<TabId> = mgr
                            .tabs
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .keys()
                            .cloned()
                            .collect();
                        mgr.history_writer.update_config(
                            crate::history::HistoryWriteMode::Encrypted(cipher),
                            latest_cfg.history.screen_max_lines,
                            live_tab_ids,
                        );
                        mgr.history_writer.flush().await;
                        mgr.broadcast_history_encryption_status(false);
                        tracing::info!(
                            "scrollback encryption key store recovered; resumed encrypted disk history persistence"
                        );
                        break;
                    }
                    Ok(Err(e)) => {
                        tracing::debug!(
                            error = %e,
                            next_retry_ms = backoff.as_millis() as u64,
                            "scrollback encryption key store still unavailable; retrying with backoff"
                        );
                        backoff = backoff.saturating_mul(2).min(max_backoff);
                    }
                    Err(e) => {
                        tracing::debug!(
                            error = %e,
                            "scrollback encryption retry task join error"
                        );
                        backoff = backoff.saturating_mul(2).min(max_backoff);
                    }
                }
            }
        });
    }

    /// Overrides the fallback timer delay for `initial_command` injection (deterministic tests).
    #[doc(hidden)]
    pub fn set_initial_command_fallback_delay(&self, delay: Duration) {
        *self
            .initial_command_fallback_delay
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = delay;
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutdown_flag.load(Ordering::Acquire)
    }

    pub async fn shutdown_notified(&self) {
        loop {
            let notified = self.shutdown_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.shutdown_flag.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Triggers graceful daemon shutdown: samples live foreground CWDs, stops PTY consumers,
    /// compacts all primary-screen checkpoints & shell histories, persists `state.json`,
    /// stops config watcher, and tears down live PTYs.
    pub fn shutdown(&self) {
        if self.shutdown_flag.swap(true, Ordering::AcqRel) {
            return;
        }
        // Notify connected remote clients IMMEDIATELY before running potentially slow
        // shutdown compaction so WS writers begin flushing ServerShuttingDown right away.
        let notified = self.notify_remote_clients_shutdown("host_stopped");
        if notified > 0 {
            tracing::info!(
                notified,
                "broadcast ServerShuttingDown(host_stopped) to remote clients"
            );
        }
        *self
            .config_watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        // 1. Sample live foreground CWDs BEFORE aborting/killing child processes.
        let live_tab_ids: Vec<TabId> = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        for tid in &live_tab_ids {
            self.sample_tab_foreground_cwd(tid, false);
        }

        // 2. Abort all PTY consumer and status watchdog tasks so terminals are quiescent during shutdown compaction.
        self.abort_all_status_watchdogs();
        let handles: Vec<tokio::task::AbortHandle> = self
            .tab_consumers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, h)| h)
            .collect();
        for h in handles {
            h.abort();
        }

        // 3a. Flush all tabs' post-watermark shell history deltas to user history BEFORE compaction.
        for tid in &live_tab_ids {
            let shell_exe = self.tab_session(tid).and_then(|t| t.shell_exe());
            self.flush_tab_shell_history_to_user(tid, shell_exe.as_deref());
        }

        // 3b. Flush & compact all tabs (including alt-screen primary snapshots) and shell histories.
        let cfg_snap = self.config();
        let shell_max_entries = cfg_snap.history.shell_max_entries;
        self.history_writer
            .compact_all_on_shutdown_blocking(live_tab_ids.clone(), shell_max_entries);

        // 3c. Re-anchor `.history_watermark` to post-compaction `shell_history` bytes.
        if cfg_snap.history.enabled && shell_max_entries > 0 {
            self.reanchor_tab_shell_history_watermarks(&live_tab_ids);
        }

        // 4. Persist final `state.json` atomically.
        self.persist_state_now();

        // 5. Release in-memory closed-tab scrollback buffers & tracked attachment temp files (P1-1).
        self.closed_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.attachment_store.cleanup_tracked();

        // 6. Close tabs and tear down live PTYs off-lock.
        let ptys: Vec<Arc<PtyHandle>> = {
            let tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
            tabs.values()
                .filter_map(|t| t.close_and_take_pty())
                .collect()
        };
        if !ptys.is_empty() {
            teardown_ptys_async(ptys);
        }

        self.shutdown_notify.notify_waiters();
    }

    /// Immediately terminates background threads and live PTYs WITHOUT running graceful
    /// shutdown compaction or rewriting `state.json` (used to emulate sudden `SIGKILL` crashes).
    pub fn terminate_without_compaction(&self) {
        if self.shutdown_flag.swap(true, Ordering::AcqRel) {
            return;
        }
        *self
            .config_watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        self.abort_all_status_watchdogs();
        let handles: Vec<tokio::task::AbortHandle> = self
            .tab_consumers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, h)| h)
            .collect();
        for h in handles {
            h.abort();
        }

        self.stop_ntfy_sync();
        self.history_writer.stop_without_compacting();
        self.closed_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        let ptys: Vec<Arc<PtyHandle>> = {
            let tabs = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
            tabs.values()
                .filter_map(|t| t.close_and_take_pty())
                .collect()
        };
        if !ptys.is_empty() {
            teardown_ptys_async(ptys);
        }

        self.shutdown_notify.notify_waiters();
    }

    /// Graceful async shutdown that drops any bound `RemoteHttpHandle` and awaits
    /// bounded graceful teardown (`unregisterConnection`) on any active Cloudflare Quick Tunnel.
    pub async fn shutdown_async(&self) {
        self.shutdown();
        self.wait_remote_clients_drain(REMOTE_SHUTDOWN_DRAIN_TIMEOUT)
            .await;
        self.stop_remote_http().await;
        self.stop_remote_tunnel().await;
        self.set_remote_tunnel_state(RemoteTunnelState::Disabled, false);
    }

    /// Builds a `ServerControl::ServerStatusReport` tailored to `is_local`:
    /// - Local clients receive `remote_listen_addr`, live-RTT `remote_tunnel`, and `remote_tunnel_logs`.
    /// - Remote clients (`!is_local`) receive scrubbed zero-leak fields (`remote_listen_addr: None`,
    ///   `remote_tunnel: RemoteTunnelState::Disabled`, `remote_tunnel_logs: []`).
    pub fn status_report_for_client(&self, is_local: bool) -> ServerControl {
        let status = self.status_snapshot();
        if is_local {
            let (remote_tunnel, remote_tunnel_logs) = self.remote_tunnel_snapshot();
            ServerControl::ServerStatusReport {
                pid: status.pid,
                version: status.version,
                vt_build_id: status.vt_build_id,
                workspace_count: status.workspace_count,
                tab_count: status.tab_count,
                local_clients: status.local_clients,
                remote_clients: status.remote_clients,
                remote_enabled: status.remote_enabled,
                remote_listen_addr: status.remote_listen_addr,
                conpty_fallback: status.conpty_fallback,
                uptime_secs: status.uptime_secs,
                remote_tunnel,
                remote_tunnel_logs,
            }
        } else {
            ServerControl::ServerStatusReport {
                pid: status.pid,
                version: status.version,
                vt_build_id: status.vt_build_id,
                workspace_count: status.workspace_count,
                tab_count: status.tab_count,
                local_clients: status.local_clients,
                remote_clients: status.remote_clients,
                remote_enabled: status.remote_enabled,
                remote_listen_addr: None,
                conpty_fallback: status.conpty_fallback,
                uptime_secs: status.uptime_secs,
                remote_tunnel: RemoteTunnelState::Disabled,
                remote_tunnel_logs: Vec::new(),
            }
        }
    }

    /// Returns a point-in-time `ServerStatus` snapshot (used by `QueryServerStatus` and HTTP status).
    pub fn status_snapshot(&self) -> ServerStatus {
        let (workspace_count, tab_count) = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            (store.workspaces().len(), store.tabs().len())
        };
        let (local_clients, remote_clients) = {
            let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let mut local = 0usize;
            let mut remote = 0usize;
            for c in clients.values().filter(|c| c.hello_done) {
                if c.is_local {
                    local += 1;
                } else {
                    remote += 1;
                }
            }
            (local, remote)
        };
        let conpty_fallback = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|t| t.is_conpty_fallback());
        let remote_enabled = self.config().remote.enabled;
        let remote_listen_addr = self
            .remote_listen_addr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        ServerStatus {
            pid: std::process::id(),
            version: dorat_core::DORAT_BUILD_VERSION.to_string(),
            vt_build_id: dorat_vt::vt_build_id().to_string(),
            workspace_count,
            tab_count,
            local_clients,
            remote_clients,
            remote_enabled,
            remote_listen_addr,
            conpty_fallback,
            uptime_secs: self.started_at.elapsed().as_secs(),
        }
    }

    /// Returns current workspaces, ordered tabs (enriched with each tab's live shell executable),
    /// and per-tab grid sizes.
    pub fn workspaces_snapshot(
        &self,
    ) -> (Vec<Workspace>, Vec<TabMeta>, BTreeMap<TabId, TabGridSize>) {
        let (workspaces, mut tabs) = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            (store.workspaces().to_vec(), store.tabs())
        };
        let cfg_shell = self
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shell
            .clone();
        let (tab_sizes, tab_shells): (BTreeMap<TabId, TabGridSize>, HashMap<TabId, String>) = {
            let map = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
            let mut sizes = BTreeMap::new();
            let mut shells = HashMap::new();
            for (id, sess) in map.iter() {
                sizes.insert(id.clone(), sess.size());
                if let Some(exe) = sess.shell_exe() {
                    shells.insert(id.clone(), exe);
                }
            }
            (sizes, shells)
        };
        for tab in &mut tabs {
            if let Some(exe) = tab_shells.get(&tab.id) {
                tab.shell = Some(exe.clone());
            } else if tab.shell.is_none() {
                tab.shell = cfg_shell.clone();
            }
        }
        (workspaces, tabs, tab_sizes)
    }

    /// Resolves the concrete [`ShellFlavor`] running in `tab_id` (P2-6 & P2-7).
    fn shell_flavor_for_tab(&self, tab_id: &str) -> ShellFlavor {
        let fg = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store
                .tab(tab_id)
                .and_then(|t| t.runtime_status.foreground_process.clone())
        };
        let tab_shell = self.tab_session(tab_id).and_then(|t| t.shell_exe());
        let cfg_shell = self
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shell
            .clone();
        let env_shell = if ShellOs::current() == ShellOs::Posix {
            std::env::var("SHELL").ok()
        } else {
            None
        };
        ShellFlavor::resolve_for_tab(
            fg.as_deref(),
            tab_shell.as_deref(),
            cfg_shell.as_deref().or(env_shell.as_deref()),
            ShellOs::current(),
        )
    }

    /// Registers a new client connection (`is_local` MUST come from the authenticated transport).
    pub fn register_client(
        &self,
        is_local: bool,
        session_token: Option<String>,
    ) -> (u64, ClientOutbound) {
        let (sender, outbound) = create_client_outbound();
        let id = self.insert_client_record(is_local, session_token, sender);
        (id, outbound)
    }

    /// Registers a client connection with custom outbound queue limits (for backpressure testing).
    pub fn register_client_with_limits(
        &self,
        is_local: bool,
        session_token: Option<String>,
        max_frames: usize,
        max_bytes: usize,
    ) -> (u64, ClientOutbound) {
        let (sender, outbound) = create_client_outbound_with_limits(max_frames, max_bytes);
        let id = self.insert_client_record(is_local, session_token, sender);
        (id, outbound)
    }

    fn insert_client_record(
        &self,
        is_local: bool,
        session_token: Option<String>,
        sender: ClientSender,
    ) -> u64 {
        let id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        let default_kind = if is_local {
            ClientKind::LocalDesktop
        } else {
            ClientKind::Web
        };
        let rec = ClientRecord {
            id,
            is_local,
            kind: default_kind,
            hello_done: false,
            vt_build_id: None,
            supports_snapshot: false,
            supports_compression: false,
            session_token,
            viewed_workspace_id: None,
            viewed_tab_id: None,
            focused: false,
            last_focus_seq: 0,
            sender,
        };
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, rec);
        id
    }

    /// Cleanly disconnects a client, removing subscriptions and updating `?1004` focus aggregation.
    pub fn disconnect_client(&self, client_id: u64) {
        let removed = self
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&client_id);
        let Some(rec) = removed else {
            return;
        };
        rec.sender.close();

        let tabs: Vec<Arc<TabSession>> = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for tab in tabs {
            tab.detach_client(client_id);
            tab.set_client_focus(client_id, false);
            self.notify_tab_focus_changed(tab.id());
        }
    }

    /// Immediately disconnects remote clients matching `session_token` (or ALL remote clients
    /// when `session_token` is `None`). Used on `/_remote/logout`, password rotation, and remote disable.
    pub fn kick_remote_clients(&self, session_token: Option<&str>) -> usize {
        let kicked_ids: Vec<u64> = {
            let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            clients
                .values()
                .filter(|c| {
                    !c.is_local
                        && session_token
                            .is_none_or(|tok| c.session_token.as_deref() == Some(tok))
                })
                .map(|c| c.id)
                .collect()
        };
        let count = kicked_ids.len();
        for cid in kicked_ids {
            self.disconnect_client(cid);
        }
        count
    }

    /// Returns whether `client_id` negotiated `supports_compression` during `Hello`.
    pub fn client_supports_compression(&self, client_id: u64) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_some_and(|c| c.supports_compression)
    }

    /// Returns the count of ALL currently registered remote (`!is_local`) client connections,
    /// regardless of whether `Hello` has completed.
    pub fn remote_client_count(&self) -> usize {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|c| !c.is_local)
            .count()
    }

    /// Closes a client's outbound queue without removing its record from `self.clients`.
    /// Preserves any already-queued graceful `closing_frame` so WS writer tasks finish
    /// flushing before unregistering via [`Self::disconnect_client`].
    pub fn close_client_outbound(&self, client_id: u64) {
        if let Some(sender) = self.client_sender(client_id) {
            sender.close();
        }
    }

    /// Broadcasts `ServerControl::ServerShuttingDown { reason }` to all currently registered
    /// remote clients (`!is_local`) and closes their outbound queues with graceful-shutdown
    /// status WITHOUT removing them from `self.clients` so [`Self::wait_remote_clients_drain`]
    /// waits for actual WebSocket flush completion.
    pub fn notify_remote_clients_shutdown(&self, reason: &str) -> usize {
        let msg = ServerControl::ServerShuttingDown {
            reason: reason.to_string(),
        };
        let Ok(frame) = WireFrame::server_control(&msg) else {
            return 0;
        };
        let remote_senders: Vec<ClientSender> = {
            let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            clients
                .values()
                .filter(|c| !c.is_local)
                .map(|c| c.sender.clone())
                .collect()
        };
        let mut notified = 0usize;
        for sender in remote_senders {
            if sender.close_with_graceful_frame(Some(frame.clone())) {
                notified += 1;
            }
        }
        notified
    }

    /// Waits up to `max_wait` (polling every 10 ms) for all active remote clients to finish
    /// flushing `ServerShuttingDown` + Close `1001` and exit via [`Self::disconnect_client`].
    pub async fn wait_remote_clients_drain(&self, max_wait: Duration) {
        if self.remote_client_count() == 0 {
            return;
        }
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            if self.remote_client_count() == 0 {
                return;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return;
            }
            let sleep_for = REMOTE_SHUTDOWN_DRAIN_POLL.min(deadline - now);
            tokio::time::sleep(sleep_for).await;
        }
    }

    /// Drives a full local IPC connection (`AsyncRead + AsyncWrite`) using length-prefixed wire frames.
    pub async fn handle_client_connection<S>(
        self: &Arc<Self>,
        stream: S,
        is_local: bool,
        session_token: Option<String>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (client_id, mut outbound) = self.register_client(is_local, session_token);
        let (mut reader, mut writer) = tokio::io::split(stream);

        let mut writer_task = tokio::spawn(async move {
            while let Some(frame) = outbound.next_frame().await {
                if let Err(e) = write_ipc_frame(&mut writer, &frame).await {
                    tracing::debug!(client_id, error = %e, "ipc writer closed");
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });

        let mut writer_finished = false;
        loop {
            tokio::select! {
                _ = &mut writer_task => {
                    writer_finished = true;
                    break;
                }
                _ = self.shutdown_notified() => {
                    break;
                }
                read_res = read_ipc_frame(&mut reader) => {
                    match read_res {
                        Ok(Some(frame)) => {
                            if let Err(e) = self.process_client_frame(client_id, frame).await {
                                tracing::debug!(client_id, error = %e, "error handling client frame");
                            }
                            if self.is_client_closed(client_id) {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            tracing::debug!(client_id, error = %e, "ipc reader error");
                            break;
                        }
                    }
                }
            }
        }

        // Wait briefly for any final closing frame (e.g., Error / ResyncRequired / Shutdown Pong)
        // to flush before closing the connection record if not already closed.
        if !self.is_client_closed(client_id) {
            self.disconnect_client(client_id);
        }
        if !writer_finished
            && tokio::time::timeout(Duration::from_secs(2), &mut writer_task)
                .await
                .is_err()
        {
            writer_task.abort();
        }
        self.disconnect_client(client_id);
    }

    fn is_client_closed(&self, client_id: u64) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_none_or(|c| c.sender.is_closed_or_evicted())
    }

    fn is_client_hello_done(&self, client_id: u64) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_some_and(|c| c.hello_done)
    }

    fn is_client_local(&self, client_id: u64) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_some_and(|c| c.is_local)
    }

    fn is_client_desktop(&self, client_id: u64) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_some_and(|c| c.hello_done && c.kind.is_desktop())
    }

    fn current_remote_host_config(&self, cfg: &Config) -> RemoteHostConfig {
        RemoteHostConfig::from_config(cfg, Some(self.opts.history_dir.display().to_string()))
    }

    /// Processes a single decoded `WireFrame` received from `client_id`.
    pub async fn process_client_frame(
        self: &Arc<Self>,
        client_id: u64,
        frame: WireFrame,
    ) -> Result<(), ServerError> {
        match frame {
            WireFrame::PtyInput { tab_id, data } => {
                if !self.is_client_hello_done(client_id) {
                    self.send_error_to(
                        client_id,
                        "hello_required",
                        "must complete Hello handshake before sending PtyInput",
                    );
                    return Ok(());
                }
                if let Some(tab) = self.tab_session(&tab_id) {
                    if !data.is_empty() {
                        // P2-05: real user input cancels any still-pending delayed initial command
                        // so delayed SSH quick-connect injection never interleaves with manual typing.
                        tab.clear_pending_initial_command();
                    }
                    tab.enqueue_pty_write(data.to_vec());
                    self.notify_tab_pty_input(&tab_id, &data);
                }
                Ok(())
            }
            WireFrame::ControlJson(ref raw) => {
                let ctrl: ClientControl = match serde_json::from_str(raw) {
                    Ok(c) => c,
                    Err(e) => {
                        self.send_error_to(
                            client_id,
                            "invalid_control_json",
                            format!("failed to parse ClientControl JSON: {e}"),
                        );
                        return Ok(());
                    }
                };
                self.process_client_control(client_id, ctrl).await
            }
            WireFrame::AttachmentUpload {
                request_id,
                tab_id,
                filename_hint: _,
                data,
            } => {
                if !self.is_client_hello_done(client_id) {
                    self.send_error_to(
                        client_id,
                        "hello_required",
                        "must complete Hello handshake before sending AttachmentUpload",
                    );
                    return Ok(());
                }
                self.handle_attachment_upload(client_id, request_id, tab_id, data)
                    .await;
                Ok(())
            }
            _ => {
                if !self.is_client_hello_done(client_id) {
                    self.send_error_to(
                        client_id,
                        "hello_required",
                        "must complete Hello handshake before sending session frames",
                    );
                    return Ok(());
                }
                self.send_error_to(
                    client_id,
                    "unexpected_frame",
                    "client may only send ControlJson, PtyInput, or AttachmentUpload frames",
                );
                Ok(())
            }
        }
    }

    /// Processes a single parsed `ClientControl` command from `client_id`.
    pub async fn process_client_control(
        self: &Arc<Self>,
        client_id: u64,
        ctrl: ClientControl,
    ) -> Result<(), ServerError> {
        let allowed_before_hello = match &ctrl {
            ClientControl::Hello { .. } | ClientControl::Ping { .. } => true,
            ClientControl::QueryServerStatus
            | ClientControl::RetryRemoteTunnel
            | ClientControl::RequestNewLocalWindow
            | ClientControl::ShutdownServer => self.is_client_local(client_id),
            _ => false,
        };
        if !allowed_before_hello && !self.is_client_hello_done(client_id) {
            self.send_error_to(
                client_id,
                "hello_required",
                "must complete Hello handshake before sending session control commands",
            );
            return Ok(());
        }

        match ctrl {
            ClientControl::Hello {
                protocol_version,
                client_kind,
                vt_build_id,
                supports_snapshot,
                dark,
                supports_compression,
                initial_attach_size,
            } => {
                self.handle_hello(
                    client_id,
                    protocol_version,
                    client_kind,
                    vt_build_id,
                    supports_snapshot,
                    dark,
                    supports_compression,
                    initial_attach_size,
                )
                .await;
            }
            ClientControl::ListState => {
                self.send_state_snapshot_to(client_id);
            }
            ClientControl::CreateWorkspace {
                name,
                color,
                icon,
                cwd,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                custom_title,
                initial_command,
            } => {
                let color = if color.trim().is_empty() {
                    DEFAULT_WORKSPACE_COLOR.to_string()
                } else {
                    color
                };
                let size = TabGridSize {
                    cols: cols.unwrap_or(MIN_COLS).max(MIN_COLS),
                    rows: rows.unwrap_or(MIN_ROWS).max(MIN_ROWS),
                    cell_w_px: cell_w_px.unwrap_or(DEFAULT_CELL_W_PX).max(1),
                    cell_h_px: cell_h_px.unwrap_or(DEFAULT_CELL_H_PX).max(1),
                };
                let effective_cwd = cwd
                    .filter(|c| Path::new(c).is_dir())
                    .or_else(resolve_default_home_cwd);
                let sanitized_title = sanitize_custom_title(custom_title);
                let sanitized_cmd = sanitize_initial_command(initial_command);
                let (ws_id, tab_id) = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    let icon = if icon.trim().is_empty() {
                        let used: Vec<&str> =
                            store.workspaces().iter().map(|w| w.icon.as_str()).collect();
                        pick_random_workspace_icon_id(&used).to_string()
                    } else {
                        normalize_workspace_icon_id(&icon).to_string()
                    };
                    let (ws_id, tab_id) =
                        store.create_workspace_with_cwd(name, color, icon, effective_cwd.clone());
                    let _ = store.set_tab_size(&tab_id, size.cols, size.rows);
                    if let Some(ref title) = sanitized_title {
                        let _ = store.set_tab_custom_title(&tab_id, Some(title.clone()));
                    }
                    (ws_id, tab_id)
                };
                if let Err(e) = self.create_and_spawn_tab_session_with_initial_command(
                    &tab_id,
                    size,
                    effective_cwd.map(PathBuf::from),
                    None,
                    sanitized_cmd,
                ) {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = store.close_tab(&tab_id);
                    self.send_error_to(client_id, "spawn_failed", e.to_string());
                    return Ok(());
                }
                self.set_active_workspace_id(Some(ws_id));
                self.mark_state_dirty();
                self.persist_state_now();
                self.broadcast_state_snapshot();
            }
            ClientControl::UpdateWorkspace {
                workspace_id,
                name,
                color,
                icon,
            } => {
                let icon = icon.map(|i| normalize_workspace_icon_id(&i).to_string());
                let res = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.update_workspace(&workspace_id, name, color, icon)
                };
                match res {
                    Ok(()) => {
                        self.mark_state_dirty();
                        self.persist_state_now();
                        self.broadcast_state_snapshot();
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::DeleteWorkspace { workspace_id } => {
                let delete_res = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    match store.delete_workspace(&workspace_id) {
                        Ok(tab_ids) => {
                            let replacement_ws = if store.workspaces().is_empty() {
                                let ws = store.create_empty_workspace(
                                    None,
                                    Some(DEFAULT_WORKSPACE_COLOR.to_string()),
                                    Some(DEFAULT_WORKSPACE_ICON_ID.to_string()),
                                );
                                Some(ws.id)
                            } else {
                                None
                            };
                            let fallback_active = replacement_ws
                                .or_else(|| store.workspaces().first().map(|w| w.id.clone()));
                            Ok((tab_ids, fallback_active))
                        }
                        Err(e) => Err(e),
                    }
                };
                match delete_res {
                    Ok((tab_ids, fallback_active)) => {
                        for tid in &tab_ids {
                            let shell_exe = self.tab_session(tid).and_then(|t| t.shell_exe());
                            self.flush_tab_shell_history_to_user(tid, shell_exe.as_deref());
                            self.teardown_tab_session(tid);
                            self.history_writer.remove_tab_dir(tid).await;
                        }
                        self.clear_clients_viewing_workspace(&workspace_id, &tab_ids);
                        {
                            let mut active = self
                                .active_workspace_id
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if active.as_deref() == Some(workspace_id.as_str()) || active.is_none()
                            {
                                *active = fallback_active;
                            }
                        }
                        self.mark_state_dirty();
                        self.persist_state_now();
                        self.broadcast_state_snapshot();
                    }
                    Err(StoreError::WorkspaceNotEmpty { active_tabs, .. }) => {
                        self.send_error_to(
                            client_id,
                            "workspace_not_empty",
                            format!(
                                "workspace still has {active_tabs} active tab(s); close all tabs before deleting"
                            ),
                        );
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::CreateTab {
                workspace_id,
                source_tab_id,
                cwd,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                custom_title,
                initial_command,
            } => {
                let size = TabGridSize {
                    cols: cols.unwrap_or(MIN_COLS).max(MIN_COLS),
                    rows: rows.unwrap_or(MIN_ROWS).max(MIN_ROWS),
                    cell_w_px: cell_w_px.unwrap_or(DEFAULT_CELL_W_PX).max(1),
                    cell_h_px: cell_h_px.unwrap_or(DEFAULT_CELL_H_PX).max(1),
                };
                let sanitized_title = sanitize_custom_title(custom_title);
                let sanitized_cmd = sanitize_initial_command(initial_command);
                let candidate_source_id = source_tab_id.or_else(|| {
                    self.clients
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&client_id)
                        .and_then(|c| c.viewed_tab_id.clone())
                });
                let effective_source_tab_id = candidate_source_id.filter(|sid| {
                    self.store
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .tab(sid)
                        .is_some_and(|t| t.workspace_id == workspace_id)
                });
                let effective_cwd = if let Some(ref src_id) = effective_source_tab_id {
                    self.sample_tab_foreground_cwd(src_id, false);
                    let source_cwd = self
                        .store
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .tab(src_id)
                        .and_then(|t| t.cwd.clone());
                    // Never fall back to client-supplied `cwd` (which may be stale) when
                    // inheriting from an existing source tab whose cwd is missing/deleted.
                    source_cwd
                        .filter(|c| Path::new(c).is_dir())
                        .or_else(resolve_default_home_cwd)
                } else {
                    cwd.filter(|c| Path::new(c).is_dir())
                        .or_else(resolve_default_home_cwd)
                };

                let tab_id = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    match store.create_tab_after(
                        &workspace_id,
                        effective_cwd.clone(),
                        effective_source_tab_id.as_deref(),
                    ) {
                        Ok(tid) => {
                            let _ = store.set_tab_size(&tid, size.cols, size.rows);
                            if let Some(ref title) = sanitized_title {
                                let _ = store.set_tab_custom_title(&tid, Some(title.clone()));
                            }
                            Ok(tid)
                        }
                        Err(e) => Err(e),
                    }
                };
                match tab_id {
                    Ok(tab_id) => {
                        if let Err(e) = self.create_and_spawn_tab_session_with_initial_command(
                            &tab_id,
                            size,
                            effective_cwd.map(PathBuf::from),
                            effective_source_tab_id.as_deref(),
                            sanitized_cmd,
                        ) {
                            {
                                let mut store =
                                    self.store.lock().unwrap_or_else(|e| e.into_inner());
                                let _ = store.close_tab(&tab_id);
                            }
                            self.history_writer.remove_tab_dir(&tab_id).await;
                            self.send_error_to(client_id, "spawn_failed", e.to_string());
                            return Ok(());
                        }
                        self.set_active_workspace_id(Some(workspace_id));
                        self.mark_state_dirty();
                        self.persist_state_now();
                        self.broadcast_state_snapshot();
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::CloseTab { tab_id } => {
                // Capture eligible local tab into an in-memory plaintext DCKP snapshot BEFORE
                // closing/tearing down the session or deleting its on-disk history directory.
                let captured_entry = self.capture_closed_local_tab(&tab_id);
                let res = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.close_tab(&tab_id)
                };
                match res {
                    Ok(_outcome) => {
                        if let Some(entry) = captured_entry {
                            self.closed_tabs
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(entry);
                        }
                        let shell_exe = self.tab_session(&tab_id).and_then(|t| t.shell_exe());
                        self.flush_tab_shell_history_to_user(&tab_id, shell_exe.as_deref());
                        self.teardown_tab_session(&tab_id);
                        self.history_writer.remove_tab_dir(&tab_id).await;
                        self.clear_clients_viewing_tab(&tab_id);
                        self.mark_state_dirty();
                        self.persist_state_now();
                        self.broadcast_state_snapshot();
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::RenameTab {
                tab_id,
                custom_title,
            } => {
                let res = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.set_tab_custom_title(&tab_id, custom_title)
                };
                match res {
                    Ok(()) => {
                        self.mark_state_dirty();
                        self.persist_state_now();
                        self.broadcast_state_snapshot();
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::ReorderTab {
                workspace_id,
                tab_id,
                new_index,
            } => {
                let res = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.reorder_tab(&workspace_id, &tab_id, new_index)
                };
                match res {
                    Ok(()) => {
                        self.mark_state_dirty();
                        self.persist_state_now();
                        self.broadcast_state_snapshot();
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::MoveTabToWorkspace {
                tab_id,
                target_workspace_id,
            } => {
                let res = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.move_tab_to_workspace(&tab_id, &target_workspace_id)
                };
                match res {
                    Ok(moved) => {
                        if moved {
                            let displaced_clients: Vec<u64> = {
                                let mut clients =
                                    self.clients.lock().unwrap_or_else(|e| e.into_inner());
                                let mut displaced = Vec::new();
                                for (&cid, rec) in clients.iter_mut() {
                                    if rec.viewed_tab_id.as_deref() == Some(tab_id.as_str())
                                        && rec.viewed_workspace_id.as_deref()
                                            != Some(target_workspace_id.as_str())
                                    {
                                        rec.viewed_tab_id = None;
                                        if rec.focused {
                                            displaced.push(cid);
                                        }
                                    }
                                }
                                displaced
                            };
                            if !displaced_clients.is_empty()
                                && let Some(tab) = self.tab_session(&tab_id)
                            {
                                for cid in displaced_clients {
                                    tab.set_client_focus(cid, false);
                                }
                                self.notify_tab_focus_changed(&tab_id);
                            }
                            self.mark_state_dirty();
                            self.persist_state_now();
                            self.broadcast_state_snapshot();
                        }
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::RestartTab { tab_id } => {
                self.handle_restart_tab(client_id, &tab_id);
            }
            ClientControl::ResetTerminal { tab_id } => {
                self.handle_reset_terminal(client_id, &tab_id);
            }
            ClientControl::AttachTab {
                tab_id,
                last_seq,
                prefer_snapshot,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason,
            } => {
                self.handle_attach_tab(
                    client_id,
                    &tab_id,
                    last_seq,
                    prefer_snapshot,
                    cols,
                    rows,
                    cell_w_px,
                    cell_h_px,
                    reason,
                )
                .await;
            }
            ClientControl::DetachTab { tab_id } => {
                self.handle_detach_tab(client_id, &tab_id);
            }
            ClientControl::ResizeTab {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason,
            } => {
                self.handle_resize_tab(client_id, &tab_id, cols, rows, cell_w_px, cell_h_px, reason);
            }
            ClientControl::SetFocus { tab_id, focused } => {
                self.handle_set_focus(client_id, tab_id, focused);
            }
            ClientControl::SetAppearance { dark } => {
                self.handle_set_appearance(client_id, dark);
            }
            ClientControl::QueryServerStatus => {
                let is_local = self.is_client_local(client_id);
                let report = self.status_report_for_client(is_local);
                self.send_control_to(client_id, &report);
            }
            ClientControl::RetryRemoteTunnel => {
                if !self.is_client_local(client_id) {
                    self.send_error_to(
                        client_id,
                        "forbidden",
                        "RetryRemoteTunnel is only permitted from local IPC clients",
                    );
                } else {
                    self.trigger_remote_tunnel_retry().await;
                }
            }
            ClientControl::RequestNewLocalWindow => {
                self.handle_request_new_local_window(client_id);
            }
            ClientControl::Ping { nonce } => {
                self.send_control_to(client_id, &ServerControl::Pong { nonce });
            }
            ClientControl::ClearHistoryCache => {
                self.handle_clear_history_cache(client_id).await;
            }
            ClientControl::UpdateHostConfig { patches } => {
                self.handle_update_host_config(client_id, patches).await;
            }
            ClientControl::ReopenClosedTab {
                workspace_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
            } => {
                self.handle_reopen_closed_tab(
                    client_id,
                    workspace_id,
                    cols,
                    rows,
                    cell_w_px,
                    cell_h_px,
                )
                .await;
            }
            ClientControl::ShutdownServer => {
                self.handle_shutdown_server(client_id);
            }
        }
        Ok(())
    }

    fn resolve_default_auto_attach_tab_id(&self) -> Option<TabId> {
        let active_ws_id = self.active_workspace_id()?;
        let tab_id = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let ws = store.workspace(&active_ws_id)?;
            if let Some(last) = ws.last_active_tab_id.as_deref()
                && ws.tab_ids.iter().any(|id| id == last)
            {
                Some(last.to_string())
            } else {
                ws.tab_ids.first().cloned()
            }
        }?;
        self.tab_session(&tab_id).map(|_| tab_id)
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_hello(
        self: &Arc<Self>,
        client_id: u64,
        protocol_version: u32,
        requested_kind: ClientKind,
        vt_build_id: Option<String>,
        supports_snapshot: bool,
        dark: Option<bool>,
        supports_compression: bool,
        initial_attach_size: Option<TabGridSize>,
    ) {
        if protocol_version != PROTOCOL_VERSION {
            let err = ServerControl::Error {
                code: "protocol_version_mismatch".to_string(),
                message: format!(
                    "protocol version mismatch: server={}, client={}",
                    PROTOCOL_VERSION, protocol_version
                ),
            };
            if let Some(sender) = self.client_sender(client_id) {
                sender.close_with_frame(WireFrame::server_control(&err).ok());
            }
            return;
        }

        let (is_local, sender) = {
            let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = clients.get_mut(&client_id) else {
                return;
            };
            // Anti-spoofing: a non-local transport can NEVER escalate to LocalDesktop.
            let effective_kind = if !rec.is_local && requested_kind == ClientKind::LocalDesktop {
                tracing::warn!(
                    client_id,
                    "remote client attempted to claim LocalDesktop; downgrading to RemoteDesktop"
                );
                ClientKind::RemoteDesktop
            } else {
                requested_kind
            };
            rec.kind = effective_kind;
            rec.hello_done = true;
            rec.vt_build_id = vt_build_id;
            rec.supports_snapshot = supports_snapshot;
            rec.supports_compression = supports_compression;
            (rec.is_local, rec.sender.clone())
        };

        // Apply host appearance preference only from local desktop clients (4A).
        if is_local
            && let Some(d) = dark
        {
            self.apply_host_appearance(d);
        }

        let auto_attached_tab_id = if initial_attach_size.is_some() {
            self.resolve_default_auto_attach_tab_id()
        } else {
            None
        };

        let cfg = self.config();
        let conpty_fallback = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|t| t.is_conpty_fallback());
        let welcome = ServerControl::Welcome {
            protocol_version: PROTOCOL_VERSION,
            vt_build_id: dorat_vt::vt_build_id().to_string(),
            server_version: dorat_core::DORAT_BUILD_VERSION.to_string(),
            server_pid: std::process::id(),
            server_instance_id: self.server_instance_id.clone(),
            resize_pull_scrollback: !cfg!(target_os = "windows"),
            scrollback_max_bytes: effective_scrollback_max_bytes(&cfg),
            continuation_max_bytes: CONTINUATION_MAX_BYTES,
            is_local,
            conpty_fallback,
            client_id,
            search_url_template: Some(cfg.content.search_url_template.clone()),
            auto_attached_tab_id: auto_attached_tab_id.clone(),
            server_os: Some(std::env::consts::OS.to_string()),
            max_attachment_bytes: Some(MAX_ATTACHMENT_BYTES),
            theme: Some(self.resolve_web_theme(&cfg)),
            host_config: Some(Box::new(self.current_remote_host_config(&cfg))),
        };
        sender.enqueue_control(&welcome);
        self.send_state_snapshot_to(client_id);
        if self.is_client_desktop(client_id) && self.is_history_encryption_paused() {
            sender.enqueue_control(&ServerControl::HistoryEncryptionStatus { paused: true });
        }

        if let (Some(size), Some(tab_id)) = (initial_attach_size, auto_attached_tab_id) {
            let (cols, rows, cell_w_px, cell_h_px) = if size.cols > 0 && size.rows > 0 {
                (
                    Some(size.cols),
                    Some(size.rows),
                    Some(size.cell_w_px.max(1)),
                    Some(size.cell_h_px.max(1)),
                )
            } else {
                (None, None, None, None)
            };
            self.handle_attach_tab(
                client_id,
                &tab_id,
                None,
                supports_snapshot,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                None,
            )
            .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_attach_tab(
        self: &Arc<Self>,
        client_id: u64,
        tab_id: &str,
        last_seq: Option<u64>,
        prefer_snapshot: bool,
        cols: Option<u16>,
        rows: Option<u16>,
        cell_w_px: Option<u32>,
        cell_h_px: Option<u32>,
        reason: Option<ResizeReason>,
    ) {
        let Some(tab) = self.tab_session(tab_id) else {
            self.send_error_to(client_id, "tab_not_found", format!("tab not found: {tab_id}"));
            return;
        };

        let ws_id = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let ws_id = store.tab(tab_id).map(|t| t.workspace_id.clone());
            if let Some(ref wid) = ws_id {
                let _ = store.set_workspace_last_active_tab(wid, tab_id);
            }
            ws_id
        };
        if let Some(ref wid) = ws_id {
            self.set_active_workspace_id(Some(wid.clone()));
            self.schedule_state_persist();
        }

        let (sender, client_kind, use_snapshot, prev_tab, old_tab_if_focused, is_focused) = {
            let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = clients.get_mut(&client_id) else {
                return;
            };
            let prev_tab = rec.viewed_tab_id.clone();
            rec.viewed_tab_id = Some(tab_id.to_string());
            rec.viewed_workspace_id = ws_id;
            let same_build = rec.vt_build_id.as_deref() == Some(dorat_vt::vt_build_id());
            let use_snap = prefer_snapshot && rec.supports_snapshot && same_build;
            let old_focused = if rec.focused && prev_tab.as_deref() != Some(tab_id) {
                prev_tab.clone()
            } else {
                None
            };
            (
                rec.sender.clone(),
                rec.kind,
                use_snap,
                prev_tab,
                old_focused,
                rec.focused,
            )
        };

        // Update ?1004 focus aggregation when a focused client switches attached tab.
        if let Some(old_tid) = old_tab_if_focused
            && let Some(old_tab) = self.tab_session(&old_tid)
        {
            old_tab.set_client_focus(client_id, false);
            self.notify_tab_focus_changed(&old_tid);
        }
        if is_focused {
            tab.set_client_focus(client_id, true);
            self.notify_tab_focus_changed(tab_id);
            self.clear_tab_attention_if_set(tab_id);
        }

        // Strict Dormant wake step 1: attach & synchronize the client FIRST so restored screen
        // history / Ready / FormatterSync frames strictly precede any resize or wake output.
        if let Err(e) = tab
            .attach_client(
                client_id,
                sender,
                last_seq,
                use_snapshot,
                &self.snapshot_budget,
            )
            .await
        {
            self.send_error_to(client_id, "attach_failed", e.to_string());
            return;
        }

        // Throttled (>= 1s) foreground CWD sampling on tab switches (macOS proc_pidinfo),
        // strictly AFTER attach_client and without broadcasting unsolicited StateSnapshot frames.
        if prev_tab.as_deref() != Some(tab_id) {
            if let Some(ref prev_tid) = prev_tab {
                self.sample_tab_foreground_cwd(prev_tid, true);
            }
            if !tab.is_dormant() {
                self.sample_tab_foreground_cwd(tab_id, true);
            }
        }

        // Strict Dormant wake step 2: apply attach-time resize subject to authorization &
        // Decision 3 arbitration strictly AFTER attach_client and BEFORE spawning a dormant PTY.
        if let (Some(c), Some(r)) = (cols, rows) {
            let effective_reason = reason.unwrap_or(match client_kind {
                ClientKind::Web => ResizeReason::WebInitialAttach,
                ClientKind::LocalDesktop | ClientKind::RemoteDesktop => {
                    ResizeReason::DesktopTabSwitch
                }
            });
            self.handle_resize_tab(
                client_id,
                tab_id,
                c,
                r,
                cell_w_px.unwrap_or(DEFAULT_CELL_W_PX),
                cell_h_px.unwrap_or(DEFAULT_CELL_H_PX),
                effective_reason,
            );
        }

        // Strict Dormant wake steps 3 & 4: if this tab was `Dormant` and we won the wake race,
        // emit the wake prefix (clearing idle prompt lines in-place with `\r\x1b[2K`, or `\r\n`
        // for partial non-prompt output) when cursor_x > 0, then spawn the shell PTY at the
        // settled size.
        if tab.clear_dormant() {
            let (cx, row_prefix) = tab.cursor_row_prefix_text();
            let wake_prefix = dormant_wake_prefix(cx, &row_prefix);
            if !wake_prefix.is_empty() {
                let events = tab.process_pty_output(wake_prefix.to_vec());
                self.dispatch_terminal_events(tab_id, events);
            }
            let saved_cwd = self
                .store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tab(tab_id)
                .and_then(|t| t.cwd.clone())
                .map(PathBuf::from);
            let cfg = self.config();
            let pty_gen = tab.next_pty_gen();
            if let Err(e) =
                self.spawn_pty_for_tab(&tab, pty_gen, cfg.shell, Vec::new(), saved_cwd, None)
            {
                tracing::warn!(tab_id = %tab_id, error = %e, "failed to wake dormant tab PTY");
                tab.set_dormant(true);
                self.send_error_to(client_id, "spawn_failed", e.to_string());
            }
        }
    }

    fn handle_detach_tab(&self, client_id: u64, tab_id: &str) {
        if let Some(tab) = self.tab_session(tab_id) {
            tab.detach_client(client_id);
            tab.set_client_focus(client_id, false);
            self.notify_tab_focus_changed(tab_id);
        }
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rec) = clients.get_mut(&client_id)
            && rec.viewed_tab_id.as_deref() == Some(tab_id)
        {
            rec.viewed_tab_id = None;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_resize_tab(
        &self,
        client_id: u64,
        tab_id: &str,
        cols: u16,
        rows: u16,
        cell_w_px: u32,
        cell_h_px: u32,
        reason: ResizeReason,
    ) {
        let Some(tab) = self.tab_session(tab_id) else {
            self.send_error_to(client_id, "tab_not_found", format!("tab not found: {tab_id}"));
            return;
        };

        let (client_kind, has_focused_desktop_on_tab) = {
            let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let Some(caller) = clients.get(&client_id) else {
                return;
            };
            let focused_desktop = clients.values().any(|c| {
                c.hello_done
                    && c.kind.is_desktop()
                    && c.focused
                    && c.viewed_tab_id.as_deref() == Some(tab_id)
            });
            (caller.kind, focused_desktop)
        };

        // 1. Source authorization: Web may ONLY send WebInitialAttach or ManualFit.
        if !reason.is_allowed_for(client_kind) {
            self.send_error_to(
                client_id,
                "forbidden_resize_reason",
                format!(
                    "resize reason {:?} is not allowed for client kind {:?}",
                    reason, client_kind
                ),
            );
            return;
        }

        // 2. Decision 3 arbitration: ignore WebInitialAttach when any desktop is focused on this tab.
        if client_kind == ClientKind::Web
            && reason == ResizeReason::WebInitialAttach
            && has_focused_desktop_on_tab
        {
            return;
        }

        // 3. Enforce minimum 80x25 grid and apply resize.
        match tab.resize(cols, rows, cell_w_px, cell_h_px) {
            Ok(Some((new_size, seq))) => {
                {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = store.set_tab_size(tab_id, new_size.cols, new_size.rows);
                }
                self.schedule_state_persist();
                let msg = ServerControl::TabResized {
                    tab_id: tab_id.to_string(),
                    cols: new_size.cols,
                    rows: new_size.rows,
                    cell_w_px: new_size.cell_w_px,
                    cell_h_px: new_size.cell_h_px,
                    seq,
                };
                self.broadcast_control(&msg);
            }
            Ok(None) => {}
            Err(e) => {
                self.send_error_to(client_id, "resize_failed", e.to_string());
            }
        }
    }

    fn handle_set_focus(&self, client_id: u64, tab_id: Option<TabId>, focused: bool) {
        let resolved_ws_id = tab_id.as_ref().and_then(|tid| {
            self.store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tab(tid)
                .map(|t| t.workspace_id.clone())
        });

        let (prev_tab, cur_tab) = {
            let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = clients.get_mut(&client_id) else {
                return;
            };
            let prev = rec.viewed_tab_id.clone();
            if let Some(tid) = tab_id {
                rec.viewed_tab_id = Some(tid);
                rec.viewed_workspace_id = resolved_ws_id.clone();
            }
            rec.focused = focused;
            if focused {
                rec.last_focus_seq = self.focus_seq.fetch_add(1, Ordering::Relaxed);
            }
            (prev, rec.viewed_tab_id.clone())
        };

        if focused
            && let Some(wid) = resolved_ws_id
        {
            self.set_active_workspace_id(Some(wid));
            self.schedule_state_persist();
        }

        // If client switched tabs, clear its focus on the previous tab first.
        if prev_tab != cur_tab
            && let Some(old_tid) = prev_tab
            && let Some(old_tab) = self.tab_session(&old_tid)
        {
            old_tab.set_client_focus(client_id, false);
            self.notify_tab_focus_changed(&old_tid);
        }

        if let Some(tid) = cur_tab {
            if let Some(tab) = self.tab_session(&tid) {
                tab.set_client_focus(client_id, focused);
                self.notify_tab_focus_changed(&tid);
            }
            if focused {
                self.clear_tab_attention_if_set(&tid);
            }
        }
    }

    fn handle_set_appearance(&self, client_id: u64, dark: bool) {
        let is_local = self
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_some_and(|c| c.is_local);
        if !is_local {
            return;
        }
        self.apply_host_appearance(dark);
    }

    fn apply_host_appearance(&self, dark: bool) {
        let prev = self.is_dark.swap(dark, Ordering::AcqRel);
        if prev == dark {
            return;
        }
        let cfg = self.config();
        let old_web_theme = self.resolve_web_theme_with_mode(&cfg, prev);
        let new_web_theme = self.resolve_web_theme_with_mode(&cfg, dark);
        let vt_theme = self.resolve_vt_theme(&cfg);
        let effective_sb = effective_scrollback_max_bytes(&cfg);
        let tabs: Vec<Arc<TabSession>> = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for tab in tabs {
            let _ = tab.apply_config_update(&vt_theme, effective_sb, cfg.history.screen_max_lines);
        }
        if old_web_theme != new_web_theme {
            self.broadcast_control(&ServerControl::ThemeChanged {
                theme: new_web_theme,
            });
        }
    }

    fn handle_request_new_local_window(&self, client_id: u64) {
        let is_local = self
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .is_some_and(|c| c.is_local);
        if !is_local {
            self.send_error_to(
                client_id,
                "forbidden",
                "RequestNewLocalWindow is only permitted from local IPC clients",
            );
            return;
        }

        // Find the most recently focused (or connected) live LocalDesktop GUI client other than caller.
        let target_sender = {
            let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            clients
                .values()
                .filter(|c| {
                    c.id != client_id
                        && c.is_local
                        && c.kind == ClientKind::LocalDesktop
                        && c.hello_done
                        && !c.sender.is_closed_or_evicted()
                })
                .max_by_key(|c| (c.focused, c.last_focus_seq, c.id))
                .map(|c| c.sender.clone())
        };

        if let Some(target) = target_sender {
            target.enqueue_control(&ServerControl::OpenNewWindow);
            self.send_control_to(client_id, &ServerControl::OpenNewWindow);
        } else {
            self.send_error_to(
                client_id,
                "no_local_gui",
                "no active local desktop GUI client is connected",
            );
        }
    }

    async fn handle_update_host_config(
        self: &Arc<Self>,
        client_id: u64,
        patches: Vec<RemoteHostConfigPatch>,
    ) {
        if !self.is_client_desktop(client_id) {
            self.send_error_to(
                client_id,
                "forbidden",
                "UpdateHostConfig is only permitted from desktop clients",
            );
            return;
        }
        if patches.is_empty() {
            return;
        }
        if patches.len() > MAX_REMOTE_HOST_CONFIG_PATCHES {
            self.send_error_to(
                client_id,
                "invalid_config",
                format!(
                    "UpdateHostConfig patch batch exceeds maximum ({MAX_REMOTE_HOST_CONFIG_PATCHES})"
                ),
            );
            return;
        }

        let mut validated = Vec::with_capacity(patches.len());
        for patch in patches {
            match patch.into_validated_config_patch() {
                Ok(cfg_patch) => validated.push(cfg_patch),
                Err(msg) => {
                    self.send_error_to(client_id, "invalid_config", msg);
                    return;
                }
            }
        }

        let current_cfg = self.config();
        if let Err(err) =
            update_config_in_place_batch(&self.opts.config_path, &current_cfg, &validated)
        {
            tracing::warn!(error = %err, "UpdateHostConfig failed to persist config.toml");
            self.send_error_to(client_id, "config_save_failed", err.to_string());
            return;
        }

        self.reload_config().await;
    }

    async fn handle_clear_history_cache(&self, client_id: u64) {
        if !self.is_client_desktop(client_id) {
            self.send_error_to(
                client_id,
                "forbidden",
                "ClearHistoryCache is only permitted from desktop clients",
            );
            return;
        }
        let tabs: Vec<Arc<TabSession>> = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for tab in tabs {
            tab.clear_pending_and_preserved_history();
        }
        let valid_tab_ids: HashSet<String> = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.tabs().into_iter().map(|t| t.id).collect()
        };
        // Snapshot each live tab's current history watermark in memory BEFORE deleting on-disk
        // tab directories so any surviving shell that later re-flushes its in-memory seeded
        // history (e.g. Bash 3.2 `history -w` or Zsh `SAVEHIST`) won't re-append seeded lines.
        {
            let _sync_guard = self
                .history_sync_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut cleared = self
                .cleared_watermarks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for tid in &valid_tab_ids {
                if !is_safe_tab_id(tid) {
                    continue;
                }
                let tab_dir = self.opts.history_dir.join(tid);
                let hist_path = tab_dir.join("shell_history");
                let snap = fs::read(&hist_path)
                    .ok()
                    .filter(|b| !b.is_empty())
                    .map(|raw| (raw.len(), extract_tail_anchor(&raw).to_vec()))
                    .or_else(|| read_history_watermark(&tab_dir));
                if let Some(wm) = snap {
                    cleared.insert(tid.clone(), wm);
                }
            }
        }
        if let Err(e) = self.history_writer.flush_and_clear_all(valid_tab_ids).await {
            tracing::warn!(error = %e, "ClearHistoryCache failed");
            self.send_error_to(client_id, "clear_history_failed", e.to_string());
            return;
        }
        // Blueprint P1-1: clear in-memory closed-tab scrollback stack while preserving master key
        // and write_cipher, then broadcast updated StateSnapshot so closed_tab_count == 0 propagates.
        self.closed_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.persist_state_now();
        self.broadcast_state_snapshot();
    }

    fn handle_shutdown_server(&self, client_id: u64) {
        let (is_local, sender) = {
            let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
            match clients.get(&client_id) {
                Some(c) => (c.is_local, c.sender.clone()),
                None => return,
            }
        };
        if !is_local {
            self.send_error_to(
                client_id,
                "forbidden",
                "ShutdownServer is only permitted from local IPC clients",
            );
            return;
        }

        let ack = ServerControl::Pong { nonce: 0 };
        sender.close_with_frame(WireFrame::server_control(&ack).ok());
        self.shutdown();
    }

    fn handle_reset_terminal(self: &Arc<Self>, client_id: u64, tab_id: &str) {
        let Some(tab) = self.tab_session(tab_id) else {
            self.send_error_to(client_id, "tab_not_found", format!("tab not found: {tab_id}"));
            return;
        };
        // Abort any incomplete escape/CSI/OSC sequence (CAN 0x18), then emit RIS (`\x1bc`) so
        // libghostty-vt executes `fullReset()` (matching Ghostty's `.reset` action) on the server
        // and broadcasts the exact bytes to all subscribed clients via `WireFrame::PtyOutput`.
        let events = tab.process_pty_output(b"\x18\x1bc".to_vec());
        self.dispatch_terminal_events(tab_id, events);
    }

    fn handle_restart_tab(self: &Arc<Self>, client_id: u64, tab_id: &str) {
        let Some(tab) = self.tab_session(tab_id) else {
            self.send_error_to(client_id, "tab_not_found", format!("tab not found: {tab_id}"));
            return;
        };
        let saved_cwd = self
            .store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tab(tab_id)
            .and_then(|t| t.cwd.clone());

        // Clear dormant flag, cancel any pending initial command, bump generation, and abort
        // any old PTY consumer & watchdog BEFORE writing divider.
        tab.clear_dormant();
        tab.clear_pending_initial_command();
        let new_gen = tab.next_pty_gen();
        self.abort_tab_status_watchdog(tab_id);
        let reset_update = tab.reset_agent_status();
        self.commit_tab_agent_status(tab_id, reset_update);
        self.notification_router
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_tab_removed(tab_id);
        if let Some(old_consumer) = self
            .tab_consumers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id)
        {
            old_consumer.abort();
        }
        if let Some(old_pty) = tab.replace_pty(new_gen, None) {
            teardown_ptys_async(vec![old_pty]);
        }

        // Preserve existing GhosttyTerminal buffer and append restart divider.
        let events = tab.process_pty_output(RESTART_DIVIDER.to_vec());
        self.dispatch_terminal_events(tab_id, events);

        let shell = self.config().shell;
        if let Err(e) = self.spawn_pty_for_tab(
            &tab,
            new_gen,
            shell,
            Vec::new(),
            saved_cwd.map(PathBuf::from),
            None,
        ) {
            self.send_error_to(client_id, "restart_failed", e.to_string());
            return;
        }

        {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let _ = store.mark_tab_restarted(tab_id);
        }
        self.broadcast_state_snapshot();
    }

    /// Directly injects raw PTY output bytes into a tab's authoritative terminal and dispatches
    /// resulting side effects (for deterministic tests and internal replay helpers).
    pub fn inject_tab_output(&self, tab_id: &str, bytes: Vec<u8>) -> bool {
        let Some(tab) = self.tab_session(tab_id) else {
            return false;
        };
        let output_bytes = bytes.len();
        let events = tab.process_pty_output(bytes);
        self.dispatch_terminal_events_with_output(tab_id, events, output_bytes);
        true
    }

    /// Replaces the running PTY inside an existing tab with a custom command (useful in tests
    /// verifying abnormal exit banners and `RestartTab`).
    pub fn spawn_custom_command_in_tab(
        self: &Arc<Self>,
        tab_id: &str,
        shell: Option<String>,
        args: Vec<String>,
        cwd: Option<PathBuf>,
    ) -> io::Result<()> {
        let tab = self
            .tab_session(tab_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "tab not found"))?;
        tab.clear_dormant();
        let new_gen = tab.next_pty_gen();
        self.abort_tab_status_watchdog(tab_id);
        if let Some(old_consumer) = self
            .tab_consumers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id)
        {
            old_consumer.abort();
        }
        if let Some(old_pty) = tab.replace_pty(new_gen, None) {
            teardown_ptys_async(vec![old_pty]);
        }
        self.spawn_pty_for_tab(&tab, new_gen, shell, args, cwd, None)
    }

    fn create_and_spawn_tab_session(
        self: &Arc<Self>,
        tab_id: &str,
        size: TabGridSize,
        cwd: Option<PathBuf>,
        source_tab_id: Option<&str>,
    ) -> Result<Arc<TabSession>, ServerError> {
        self.create_and_spawn_tab_session_with_initial_command(tab_id, size, cwd, source_tab_id, None)
    }

    fn create_and_spawn_tab_session_with_initial_command(
        self: &Arc<Self>,
        tab_id: &str,
        size: TabGridSize,
        cwd: Option<PathBuf>,
        source_tab_id: Option<&str>,
        initial_command: Option<String>,
    ) -> Result<Arc<TabSession>, ServerError> {
        let cfg = self.config();
        let vt_theme = self.resolve_vt_theme(&cfg);
        let effective_sb = effective_scrollback_max_bytes(&cfg);
        let tab = TabSession::new(
            tab_id.to_string(),
            size,
            effective_sb,
            cfg.history.screen_max_lines,
            &vt_theme,
            Some(self.history_writer.clone()),
        )?;
        tab.apply_perception_config(
            cfg.high_output_threshold_bytes_per_sec,
            cfg.tasks.clone(),
            cfg.notifications.include_prompt_summary,
        );
        let pty_gen = tab.next_pty_gen();
        let has_initial_cmd = if let Some(cmd) = initial_command {
            // Blueprint P1-4: mark sticky flag & arm pending command BEFORE spawning PTY so even
            // an immediate OSC 133;A prompt from a fast shell catches the single-shot injection.
            tab.mark_launched_with_initial_command();
            tab.set_pending_initial_command(pty_gen, cmd);
            true
        } else {
            false
        };
        self.tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tab_id.to_string(), Arc::clone(&tab));

        if let Err(e) =
            self.spawn_pty_for_tab(&tab, pty_gen, cfg.shell, Vec::new(), cwd, source_tab_id)
        {
            tab.clear_pending_initial_command();
            self.tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(tab_id);
            return Err(ServerError::Io(e));
        }
        if has_initial_cmd {
            self.arm_initial_command_fallback(&tab, pty_gen);
        }
        Ok(tab)
    }

    fn arm_initial_command_fallback(self: &Arc<Self>, tab: &Arc<TabSession>, pty_gen: u64) {
        let delay = *self
            .initial_command_fallback_delay
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mgr = Arc::clone(self);
        let tab_ref = Arc::clone(tab);
        // For production fallback delays (>= 300ms), avoid injecting while a slow login shell is
        // actively streaming startup output: defer in 100ms increments up to a bounded ceiling
        // (max 3s) until output settles quiet for >= 200ms (or OSC 133;A / user input fires first).
        // Short deterministic test delays (< 300ms) fire directly after `delay`.
        let adaptive_ceiling = if delay >= Duration::from_millis(300) {
            (delay * 5).min(Duration::from_secs(3))
        } else {
            delay
        };
        let quiet_window = Duration::from_millis(200);
        let poll_step = Duration::from_millis(100);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let start = Instant::now();
                tokio::select! {
                    _ = mgr.shutdown_notified() => return,
                    _ = tokio::time::sleep(delay) => {}
                }
                while adaptive_ceiling > delay && start.elapsed() < adaptive_ceiling {
                    if tab_ref.is_closed()
                        || tab_ref.current_pty_gen() != pty_gen
                        || !tab_ref.has_pending_initial_command(pty_gen)
                    {
                        return;
                    }
                    let still_initializing = match tab_ref.last_pty_output_age() {
                        Some(age) => age < quiet_window,
                        None => true,
                    };
                    if !still_initializing {
                        break;
                    }
                    let remaining = adaptive_ceiling.saturating_sub(start.elapsed());
                    let step = poll_step.min(remaining);
                    if step.is_zero() {
                        break;
                    }
                    tokio::select! {
                        _ = mgr.shutdown_notified() => return,
                        _ = tokio::time::sleep(step) => {}
                    }
                }
                if !tab_ref.is_closed() && tab_ref.current_pty_gen() == pty_gen {
                    mgr.try_flush_pending_initial_command(&tab_ref, pty_gen);
                }
            });
        } else {
            let _ = std::thread::Builder::new()
                .name("dorat-initcmd".to_string())
                .spawn(move || {
                    let start = Instant::now();
                    std::thread::sleep(delay);
                    while adaptive_ceiling > delay && start.elapsed() < adaptive_ceiling {
                        if mgr.is_shutting_down()
                            || tab_ref.is_closed()
                            || tab_ref.current_pty_gen() != pty_gen
                            || !tab_ref.has_pending_initial_command(pty_gen)
                        {
                            return;
                        }
                        let still_initializing = match tab_ref.last_pty_output_age() {
                            Some(age) => age < quiet_window,
                            None => true,
                        };
                        if !still_initializing {
                            break;
                        }
                        let remaining = adaptive_ceiling.saturating_sub(start.elapsed());
                        let step = poll_step.min(remaining);
                        if step.is_zero() {
                            break;
                        }
                        std::thread::sleep(step);
                    }
                    if !mgr.is_shutting_down()
                        && !tab_ref.is_closed()
                        && tab_ref.current_pty_gen() == pty_gen
                    {
                        mgr.try_flush_pending_initial_command(&tab_ref, pty_gen);
                    }
                });
        }
    }

    fn try_flush_pending_initial_command(&self, tab: &TabSession, expected_gen: u64) -> bool {
        if tab.is_closed() || tab.current_pty_gen() != expected_gen {
            return false;
        }
        let Some(cmd) = tab.take_pending_initial_command_if_gen(expected_gen) else {
            return false;
        };
        let mut payload = cmd.into_bytes();
        payload.push(b'\r');
        tab.enqueue_pty_write_for_gen(expected_gen, payload);
        true
    }

    /// Captures a manually closed local tab into a pure-value plaintext `DCKP` snapshot for
    /// [`ClosedLocalTabs`], excluding tabs launched with an `initial_command` or running a
    /// remote/multiplexer process (Blueprint P1-1, P1-2, P1-4).
    fn capture_closed_local_tab(&self, tab_id: &str) -> Option<ClosedTabEntry> {
        let tab = self.tab_session(tab_id)?;
        if tab.was_launched_with_initial_command() {
            return None;
        }

        let (meta, tab_index) = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let meta = store.tab(tab_id)?.clone();
            let idx = store
                .workspace(&meta.workspace_id)
                .and_then(|ws| ws.tab_ids.iter().position(|id| id == tab_id))
                .unwrap_or(0);
            (meta, idx)
        };

        // Check both live foreground process AND cached PaneRuntimeStatus for remote/multiplexer tools.
        // Pass `is_remote_or_multiplexer_process` (not `&|_| true`) so Windows BFS specifically
        // locates remote/multiplexer descendants rather than stopping at the shallowest child.
        if let Some(fg) = tab.foreground_process(&is_remote_or_multiplexer_process)
            && is_remote_or_multiplexer_process(&fg.name)
        {
            return None;
        }
        if meta
            .runtime_status
            .foreground_process
            .as_deref()
            .is_some_and(is_remote_or_multiplexer_process)
        {
            return None;
        }

        // Sample latest CWD if live, or hydrate (and decrypt via history_cipher_provider) if dormant
        // BEFORE capturing primary-screen checkpoint and deleting on-disk history files (P1-1).
        let latest_cwd = if tab.is_dormant() {
            tab.hydrate_for_checkpoint_capture();
            meta.cwd.clone()
        } else {
            self.sample_tab_foreground_cwd(tab_id, false);
            self.store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tab(tab_id)
                .and_then(|t| t.cwd.clone())
                .or(meta.cwd)
        };

        let screen_max_lines = self.config().history.screen_max_lines;
        let size = tab.size();
        let scrollback_ckpt = match tab.capture_primary_checkpoint(screen_max_lines, true) {
            CaptureOutcome::Captured(ckpt) if !ckpt.replay.is_empty() => {
                let header = CheckpointHeader {
                    cols: ckpt.cols,
                    rows: ckpt.rows,
                    max_lines: ckpt.max_lines,
                    last_seq: ckpt.last_seq,
                };
                // Blueprint P1-1: ClosedLocalTabs ALWAYS stores plaintext DCKP (`flags == 0x00`).
                encode_checkpoint(&header, &ckpt.replay).unwrap_or_default()
            }
            _ => Vec::new(),
        };

        Some(ClosedTabEntry {
            entry_id: 0,
            workspace_id: meta.workspace_id,
            tab_index,
            custom_title: meta.custom_title,
            cwd: latest_cwd,
            cols: size.cols,
            rows: size.rows,
            scrollback_ckpt,
        })
    }

    async fn handle_reopen_closed_tab(
        self: &Arc<Self>,
        client_id: u64,
        requested_workspace_id: Option<WorkspaceId>,
        cols: Option<u16>,
        rows: Option<u16>,
        cell_w_px: Option<u32>,
        cell_h_px: Option<u32>,
    ) {
        // Serialize concurrent ReopenClosedTab requests to preserve strict LIFO and peek-before-pop.
        let _reopen_guard = self.reopen_lock.lock().await;

        let Some(entry) = self
            .closed_tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peek()
            .cloned()
        else {
            return;
        };

        let (target_ws_id, insert_index) = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            if store.workspace(&entry.workspace_id).is_some() {
                (entry.workspace_id.clone(), Some(entry.tab_index))
            } else if let Some(ref req_ws) = requested_workspace_id
                && store.workspace(req_ws).is_some()
            {
                (req_ws.clone(), None)
            } else if let Some(active_ws) = self
                .active_workspace_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .filter(|id| store.workspace(id).is_some())
            {
                (active_ws.clone(), None)
            } else if let Some(first_ws) = store.workspaces().first() {
                (first_ws.id.clone(), None)
            } else {
                return;
            }
        };

        let effective_cwd = entry
            .cwd
            .clone()
            .filter(|c| Path::new(c).is_dir())
            .or_else(resolve_default_home_cwd);

        let size = TabGridSize {
            cols: cols.unwrap_or(entry.cols).max(MIN_COLS),
            rows: rows.unwrap_or(entry.rows).max(MIN_ROWS),
            cell_w_px: cell_w_px.unwrap_or(DEFAULT_CELL_W_PX).max(1),
            cell_h_px: cell_h_px.unwrap_or(DEFAULT_CELL_H_PX).max(1),
        };

        let tab_id = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            match store.create_tab_at(&target_ws_id, effective_cwd.clone(), insert_index) {
                Ok(tid) => {
                    let _ = store.set_tab_size(&tid, size.cols, size.rows);
                    if let Some(ref title) = entry.custom_title {
                        let _ = store.set_tab_custom_title(&tid, Some(title.clone()));
                    }
                    tid
                }
                Err(e) => {
                    self.send_error_to(client_id, "store_error", e.to_string());
                    return;
                }
            }
        };

        let cfg = self.config();
        let vt_theme = self.resolve_vt_theme(&cfg);
        let effective_sb = effective_scrollback_max_bytes(&cfg);
        let tab = match TabSession::new(
            tab_id.clone(),
            size,
            effective_sb,
            cfg.history.screen_max_lines,
            &vt_theme,
            Some(self.history_writer.clone()),
        ) {
            Ok(t) => t,
            Err(e) => {
                let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                let _ = store.close_tab(&tab_id);
                self.send_error_to(client_id, "spawn_failed", e.to_string());
                return;
            }
        };
        tab.apply_perception_config(
            cfg.high_output_threshold_bytes_per_sec,
            cfg.tasks.clone(),
            cfg.notifications.include_prompt_summary,
        );

        // Silently replay plaintext DCKP scrollback BEFORE spawning fresh shell PTY so zero
        // phantom query responses can ever hit the new PTY.
        if !entry.scrollback_ckpt.is_empty()
            && let Err(e) = tab.seed_reopened_checkpoint(&entry.scrollback_ckpt, size)
        {
            tracing::warn!(
                tab_id = %tab_id,
                error = %e,
                "failed to replay closed-tab scrollback checkpoint; continuing with fresh shell"
            );
        }

        let pty_gen = tab.next_pty_gen();
        self.tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tab_id.clone(), Arc::clone(&tab));

        if let Err(e) = self.spawn_pty_for_tab(
            &tab,
            pty_gen,
            cfg.shell,
            Vec::new(),
            effective_cwd.map(PathBuf::from),
            None,
        ) {
            self.tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&tab_id);
            {
                let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                let _ = store.close_tab(&tab_id);
            }
            self.history_writer.remove_tab_dir(&tab_id).await;
            self.send_error_to(client_id, "spawn_failed", e.to_string());
            // Reopen-before-pop: leave top entry intact on spawn failure.
            return;
        }

        // Atomic pop ONLY after tab creation + replay + PTY spawn succeed.
        let remaining_closed_count = {
            let mut stack = self.closed_tabs.lock().unwrap_or_else(|e| e.into_inner());
            let _ = stack.pop_matching(entry.entry_id);
            stack.len()
        };

        // Blueprint P1-1 + Audit P1-02: persist crash-safe baseline checkpoint ONLY when disk
        // history writing is actively enabled (never write plaintext while encryption is paused).
        if self.history_writer.is_enabled() && !entry.scrollback_ckpt.is_empty() {
            self.history_writer.compact_tab(&tab_id, true).await;
        }

        self.set_active_workspace_id(Some(target_ws_id.clone()));
        self.mark_state_dirty();
        self.persist_state_now();
        self.broadcast_state_snapshot();

        // Blueprint P1-2: unicast TabReopened strictly to the requesting client.
        self.send_control_to(
            client_id,
            &ServerControl::TabReopened {
                workspace_id: target_ws_id,
                tab_id,
                closed_tab_count: remaining_closed_count,
            },
        );
    }

    async fn handle_attachment_upload(
        &self,
        client_id: u64,
        request_id: u64,
        tab_id: TabId,
        data: Bytes,
    ) {
        if self.tab_session(&tab_id).is_none() {
            self.send_control_to(
                client_id,
                &ServerControl::AttachmentUploadFailed {
                    request_id,
                    tab_id,
                    code: "invalid_tab".to_string(),
                    message: "target tab does not exist".to_string(),
                },
            );
            return;
        }
        if data.is_empty() {
            self.send_control_to(
                client_id,
                &ServerControl::AttachmentUploadFailed {
                    request_id,
                    tab_id,
                    code: "unsupported_type".to_string(),
                    message: "attachment payload is empty".to_string(),
                },
            );
            return;
        }
        if data.len() > MAX_ATTACHMENT_BYTES {
            self.send_control_to(
                client_id,
                &ServerControl::AttachmentUploadFailed {
                    request_id,
                    tab_id,
                    code: "too_large".to_string(),
                    message: format!(
                        "attachment exceeds {} byte upload limit",
                        MAX_ATTACHMENT_BYTES
                    ),
                },
            );
            return;
        }
        if detect_image_format(&data).is_none() {
            self.send_control_to(
                client_id,
                &ServerControl::AttachmentUploadFailed {
                    request_id,
                    tab_id,
                    code: "unsupported_type".to_string(),
                    message: "only PNG, JPEG, WebP, and GIF images are supported".to_string(),
                },
            );
            return;
        }

        let permit = match tokio::time::timeout(
            ATTACHMENT_SEMAPHORE_TIMEOUT,
            Arc::clone(&self.attachment_semaphore).acquire_owned(),
        )
        .await
        {
            Ok(Ok(p)) => p,
            _ => {
                self.send_control_to(
                    client_id,
                    &ServerControl::AttachmentUploadFailed {
                        request_id,
                        tab_id,
                        code: "busy".to_string(),
                        message: "server is busy processing other attachments".to_string(),
                    },
                );
                return;
            }
        };

        let store = Arc::clone(&self.attachment_store);
        let save_res = tokio::task::spawn_blocking(move || store.save_validated_image(&data)).await;
        drop(permit);

        match save_res {
            Ok(Ok(saved)) => {
                let remote_path = saved.path.to_string_lossy().into_owned();
                let flavor = self.shell_flavor_for_tab(&tab_id);
                match escape_path_for_flavor(&remote_path, flavor) {
                    Ok(escaped_path) => {
                        self.send_control_to(
                            client_id,
                            &ServerControl::AttachmentUploaded {
                                request_id,
                                tab_id,
                                remote_path,
                                escaped_path,
                            },
                        );
                    }
                    Err(e) => {
                        self.send_control_to(
                            client_id,
                            &ServerControl::AttachmentUploadFailed {
                                request_id,
                                tab_id,
                                code: "unsafe_shell_path".to_string(),
                                message: e.to_string(),
                            },
                        );
                    }
                }
            }
            Ok(Err(AttachmentError::TooLarge { .. })) => {
                self.send_control_to(
                    client_id,
                    &ServerControl::AttachmentUploadFailed {
                        request_id,
                        tab_id,
                        code: "too_large".to_string(),
                        message: format!(
                            "attachment exceeds {} byte upload limit",
                            MAX_ATTACHMENT_BYTES
                        ),
                    },
                );
            }
            Ok(Err(AttachmentError::UnsupportedFormat | AttachmentError::Empty)) => {
                self.send_control_to(
                    client_id,
                    &ServerControl::AttachmentUploadFailed {
                        request_id,
                        tab_id,
                        code: "unsupported_type".to_string(),
                        message: "only PNG, JPEG, WebP, and GIF images are supported".to_string(),
                    },
                );
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "failed to save uploaded attachment");
                self.send_control_to(
                    client_id,
                    &ServerControl::AttachmentUploadFailed {
                        request_id,
                        tab_id,
                        code: "io_error".to_string(),
                        message: e.to_string(),
                    },
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, "attachment save blocking task failed");
                self.send_control_to(
                    client_id,
                    &ServerControl::AttachmentUploadFailed {
                        request_id,
                        tab_id,
                        code: "io_error".to_string(),
                        message: "internal server error saving attachment".to_string(),
                    },
                );
            }
        }
    }

    fn spawn_pty_for_tab(
        self: &Arc<Self>,
        tab: &Arc<TabSession>,
        pty_gen: u64,
        shell: Option<String>,
        args: Vec<String>,
        cwd: Option<PathBuf>,
        source_tab_id: Option<&str>,
    ) -> io::Result<()> {
        let size = tab.size();
        let cfg = self.config();
        let tab_id_str = tab.id().to_string();
        let (history_file, history_max_entries) =
            if cfg.history.enabled && cfg.history.shell_max_entries > 0 && is_safe_tab_id(&tab_id_str)
            {
                let tab_dir = self.opts.history_dir.join(&tab_id_str);
                if let Err(e) = std::fs::create_dir_all(&tab_dir) {
                    tracing::warn!(
                        tab_id = %tab_id_str,
                        dir = %tab_dir.display(),
                        error = %e,
                        "failed to create per-tab history directory before PTY spawn"
                    );
                    (None, 0)
                } else {
                    let hist_path = self.prepare_tab_shell_history_for_spawn(
                        &tab_id_str,
                        &tab_dir,
                        shell.as_deref(),
                        source_tab_id,
                        cfg.history.shell_max_entries,
                    );
                    (Some(hist_path), cfg.history.shell_max_entries)
                }
            } else {
                (None, 0)
            };

        let effective_cwd = cwd.filter(|p| p.is_dir());
        let baseline_cwd = effective_cwd.clone();
        let (out_tx, mut out_rx) = mpsc::channel::<PtyOutputMsg>(256);

        let spawn_opts = PtySpawnOpts {
            shell,
            args,
            cwd: effective_cwd,
            env: Vec::new(),
            size: PtySize {
                cols: size.cols,
                rows: size.rows,
                cell_w_px: size.cell_w_px,
                cell_h_px: size.cell_h_px,
            },
            tab_id: Some(tab_id_str),
            history_file,
            history_max_entries,
        };

        let pty = Arc::new(spawn_pty(spawn_opts, move |msg| {
            let _ = out_tx.blocking_send(msg);
        })?);

        // Seed OS CWD baseline after child execve so subsequent `cd` changes are detected
        // while an unchanged local shell cwd never clobbers OSC 7 updates.
        let initial_os_cwd = baseline_cwd.or_else(|| pty.foreground_cwd());
        tab.reset_os_cwd_baseline(initial_os_cwd);
        tab.reset_pty_output_timestamp();

        if let Some(old) = tab.replace_pty(pty_gen, Some(pty)) {
            teardown_ptys_async(vec![old]);
        }

        let tab_id = tab.id().to_string();
        let tab_ref = Arc::clone(tab);
        let mgr_ref = Arc::clone(self);

        // Spawn sequential FIFO consumer task: coalesces immediately-available `Data` chunks
        // up to 64 KiB BEFORE `SeqEventRing` so bursts get a single contiguous `seq`, while
        // guaranteeing every drained `Data` chunk is processed strictly BEFORE `Exited`.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let handle = rt.spawn(async move {
                while let Some(msg) = out_rx.recv().await {
                    if tab_ref.is_closed() || tab_ref.current_pty_gen() != pty_gen {
                        break;
                    }
                    match msg {
                        PtyOutputMsg::Data(mut bytes) => {
                            let mut deferred_exit = None;
                            while bytes.len() < PTY_COALESCE_MAX_BYTES {
                                match out_rx.try_recv() {
                                    Ok(PtyOutputMsg::Data(more)) => {
                                        bytes.extend_from_slice(&more);
                                    }
                                    Ok(PtyOutputMsg::Exited(status)) => {
                                        deferred_exit = Some(status);
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if tab_ref.is_closed() || tab_ref.current_pty_gen() != pty_gen {
                                break;
                            }
                            let output_bytes = bytes.len();
                            let events = tab_ref.process_pty_output_for_gen(pty_gen, bytes);
                            if !events.is_empty() || tab_ref.current_pty_gen() == pty_gen {
                                mgr_ref.dispatch_terminal_events_with_output(
                                    &tab_id,
                                    events,
                                    output_bytes,
                                );
                            }
                            if let Some(status) = deferred_exit {
                                if !tab_ref.is_closed() && tab_ref.current_pty_gen() == pty_gen {
                                    mgr_ref.handle_tab_process_exit(&tab_id, status);
                                }
                                break;
                            }
                        }
                        PtyOutputMsg::Exited(status) => {
                            if !tab_ref.is_closed() && tab_ref.current_pty_gen() == pty_gen {
                                mgr_ref.handle_tab_process_exit(&tab_id, status);
                            }
                            break;
                        }
                    }
                }
            });
            self.tab_consumers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(tab.id().to_string(), handle.abort_handle());
        } else {
            // Fallback thread if `ServerManager::new` is called outside a tokio runtime.
            let _ = std::thread::Builder::new()
                .name(format!("dorat-ptyrx-{}", &tab_id[..tab_id.len().min(10)]))
                .spawn(move || {
                    while let Some(msg) = out_rx.blocking_recv() {
                        if tab_ref.is_closed() || tab_ref.current_pty_gen() != pty_gen {
                            break;
                        }
                        match msg {
                            PtyOutputMsg::Data(mut bytes) => {
                                let mut deferred_exit = None;
                                while bytes.len() < PTY_COALESCE_MAX_BYTES {
                                    match out_rx.try_recv() {
                                        Ok(PtyOutputMsg::Data(more)) => {
                                            bytes.extend_from_slice(&more);
                                        }
                                        Ok(PtyOutputMsg::Exited(status)) => {
                                            deferred_exit = Some(status);
                                            break;
                                        }
                                        Err(_) => break,
                                    }
                                }
                                if tab_ref.is_closed() || tab_ref.current_pty_gen() != pty_gen {
                                    break;
                                }
                                let output_bytes = bytes.len();
                                let events = tab_ref.process_pty_output_for_gen(pty_gen, bytes);
                                if !events.is_empty() || tab_ref.current_pty_gen() == pty_gen {
                                    mgr_ref.dispatch_terminal_events_with_output(
                                        &tab_id,
                                        events,
                                        output_bytes,
                                    );
                                }
                                if let Some(status) = deferred_exit {
                                    if !tab_ref.is_closed() && tab_ref.current_pty_gen() == pty_gen {
                                        mgr_ref.handle_tab_process_exit(&tab_id, status);
                                    }
                                    break;
                                }
                            }
                            PtyOutputMsg::Exited(status) => {
                                if !tab_ref.is_closed() && tab_ref.current_pty_gen() == pty_gen {
                                    mgr_ref.handle_tab_process_exit(&tab_id, status);
                                }
                                break;
                            }
                        }
                    }
                });
        }

        Ok(())
    }

    fn handle_tab_process_exit(&self, tab_id: &str, status: dorat_pty::PtyExitStatus) {
        let outcome = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.on_tab_process_exit(tab_id, status.code, status.signal.clone())
        };

        match outcome {
            Ok(Some(_close_outcome)) => {
                // Clean exit 0 (non-signaled): auto-closed by WorkspaceStore (Decision 1A).
                let shell_exe = self.tab_session(tab_id).and_then(|t| t.shell_exe());
                self.flush_tab_shell_history_to_user(tab_id, shell_exe.as_deref());
                self.teardown_tab_session(tab_id);
                self.history_writer.remove_tab_dir_nowait(tab_id);
                self.clear_clients_viewing_tab(tab_id);
                self.mark_state_dirty();
                self.persist_state_now();
                self.broadcast_control(&ServerControl::TabExited {
                    tab_id: tab_id.to_string(),
                    code: status.code,
                    signal: status.signal,
                    auto_closed: true,
                });
                self.broadcast_state_snapshot();
            }
            Ok(None) => {
                // Abnormal exit (non-zero or signaled): flush post-watermark history once
                // while keeping tab with exit banner + Restart button until restarted/closed.
                let shell_exe = self.tab_session(tab_id).and_then(|t| t.shell_exe());
                self.flush_tab_shell_history_to_user(tab_id, shell_exe.as_deref());
                self.abort_tab_status_watchdog(tab_id);
                if let Some(tab) = self.tab_session(tab_id) {
                    tab.clear_pending_initial_command();
                    let exit_gen = tab.next_pty_gen();
                    if let Some(old_pty) = tab.replace_pty(exit_gen, None) {
                        teardown_ptys_async(vec![old_pty]);
                    }
                    let update = tab.update_agent_status(|tracker, ctx| {
                        tracker.on_root_pty_exit(false, ctx);
                    });
                    self.commit_tab_agent_status(tab_id, update);
                }
                self.broadcast_control(&ServerControl::TabExited {
                    tab_id: tab_id.to_string(),
                    code: status.code,
                    signal: status.signal,
                    auto_closed: false,
                });
                self.broadcast_state_snapshot();
            }
            Err(_) => {
                // Tab was already manually closed; ignore stale exit.
            }
        }
    }

    fn dispatch_terminal_events(&self, tab_id: &str, events: Vec<TerminalEvent>) {
        self.dispatch_terminal_events_with_output(tab_id, events, 0);
    }

    fn dispatch_terminal_events_with_output(
        &self,
        tab_id: &str,
        events: Vec<TerminalEvent>,
        output_bytes: usize,
    ) {
        if events.is_empty() && output_bytes == 0 {
            return;
        }
        let mut state_dirty = false;
        let mut persist_needed = false;
        let mut status_events = Vec::new();
        let mut pending_osc_title: Option<String> = None;
        let mut saw_prompt_start = false;
        let mut saw_bell = false;
        const TAB_NOTIFICATION_MIN_INTERVAL: Duration = Duration::from_secs(1);

        for ev in events {
            match ev {
                TerminalEvent::WritePty(_) | TerminalEvent::RenderHold(_) => {}
                TerminalEvent::ProgramStatus(report) => {
                    status_events.push(StatusInputEvent::ProgramStatus(report));
                }
                TerminalEvent::SemanticPrompt(sem) => {
                    if sem.kind == SemanticPromptKind::PromptStart {
                        saw_prompt_start = true;
                    }
                    status_events.push(StatusInputEvent::SemanticPrompt(sem));
                }
                TerminalEvent::ProgressReport { state, progress } => {
                    status_events.push(StatusInputEvent::ProgressReport(state, progress));
                }
                TerminalEvent::TitleChanged(title) => {
                    // Feed raw OSC title to `TabAgentStatusTracker` for agent detection while
                    // forwarding the latest title to `TabMeta` below.
                    status_events.push(StatusInputEvent::TitleChanged(title.clone()));
                    pending_osc_title = Some(title);
                }
                TerminalEvent::PwdChanged(raw_uri) => {
                    if let Some(path) =
                        parse_osc7_uri_to_local_path(&raw_uri, self.local_hostname.as_deref())
                    {
                        let cwd_str = path.to_string_lossy().into_owned();
                        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                        if store.set_tab_cwd(tab_id, Some(cwd_str)).is_ok() {
                            state_dirty = true;
                            persist_needed = true;
                        }
                    }
                }
                TerminalEvent::ClipboardWrite(payload) => {
                    let text = String::from_utf8_lossy(&payload).into_owned();
                    let msg = ServerControl::ClipboardWrite {
                        tab_id: tab_id.to_string(),
                        text,
                    };
                    // OSC 52 write routes ONLY to currently focused viewers of this tab.
                    let targets: Vec<ClientSender> = {
                        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
                        clients
                            .values()
                            .filter(|c| {
                                c.hello_done
                                    && c.focused
                                    && c.viewed_tab_id.as_deref() == Some(tab_id)
                            })
                            .map(|c| c.sender.clone())
                            .collect()
                    };
                    for sender in targets {
                        sender.enqueue_control(&msg);
                    }
                }
                TerminalEvent::Bell => {
                    // P2-1: Coalesce duplicate BEL events within one batch, suppress redundant
                    // `TabAttention(true)` broadcasts when attention is already set, and rate-limit
                    // Bell desktop notifications per tab (1/s) to prevent control-queue eviction.
                    if saw_bell {
                        continue;
                    }
                    saw_bell = true;
                    let (attention_changed, title) = {
                        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                        let was_attention = store.tab(tab_id).is_some_and(|t| t.attention);
                        let _ = store.set_tab_attention(tab_id, true);
                        let now_attention = store.tab(tab_id).is_some_and(|t| t.attention);
                        let title = store
                            .tab(tab_id)
                            .map(|t| t.display_title().to_string())
                            .unwrap_or_else(|| "Terminal".to_string());
                        (!was_attention && now_attention, title)
                    };
                    if attention_changed {
                        self.broadcast_control(&ServerControl::TabAttention {
                            tab_id: tab_id.to_string(),
                            attention: true,
                        });
                    }
                    let allow_notify = self
                        .tab_session(tab_id)
                        .is_none_or(|tab| tab.allow_bell_notification(TAB_NOTIFICATION_MIN_INTERVAL));
                    if allow_notify
                        && let Some(target) = self.pick_single_notification_target()
                    {
                        target.enqueue_control(&ServerControl::DesktopNotification {
                            tab_id: tab_id.to_string(),
                            title,
                            body: "Terminal bell".to_string(),
                            subtitle: None,
                            slot_id: None,
                            category: None,
                        });
                    }
                }
                TerminalEvent::DesktopNotification { title, body } => {
                    let attention_changed = {
                        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                        let was_attention = store.tab(tab_id).is_some_and(|t| t.attention);
                        let _ = store.set_tab_attention(tab_id, true);
                        let now_attention = store.tab(tab_id).is_some_and(|t| t.attention);
                        !was_attention && now_attention
                    };
                    if attention_changed {
                        self.broadcast_control(&ServerControl::TabAttention {
                            tab_id: tab_id.to_string(),
                            attention: true,
                        });
                    }
                    let allow_notify = self
                        .tab_session(tab_id)
                        .is_none_or(|tab| tab.allow_osc9_notification(TAB_NOTIFICATION_MIN_INTERVAL));
                    if allow_notify
                        && let Some(target) = self.pick_single_notification_target()
                    {
                        target.enqueue_control(&ServerControl::DesktopNotification {
                            tab_id: tab_id.to_string(),
                            title,
                            body,
                            subtitle: None,
                            slot_id: None,
                            category: None,
                        });
                    }
                }
            }
        }

        if saw_prompt_start
            && let Some(tab) = self.tab_session(tab_id)
        {
            self.try_flush_pending_initial_command(&tab, tab.current_pty_gen());
        }

        if (!status_events.is_empty() || output_bytes > 0)
            && let Some(tab) = self.tab_session(tab_id)
        {
            let threshold = self
                .config
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .high_output_threshold_bytes_per_sec;
            let update = tab.update_agent_status(|tracker, ctx| {
                tracker.set_high_output_threshold(threshold);
                for sev in status_events {
                    match sev {
                        StatusInputEvent::TitleChanged(raw_title) => {
                            tracker.on_title_changed(&raw_title, ctx);
                        }
                        StatusInputEvent::ProgramStatus(report) => {
                            tracker.on_program_status(report, ctx);
                        }
                        StatusInputEvent::SemanticPrompt(sem) => {
                            tracker.on_semantic_prompt(sem, ctx);
                        }
                        StatusInputEvent::ProgressReport(state, progress) => {
                            tracker.on_progress_report(state, progress, ctx);
                        }
                    }
                }
                if output_bytes > 0 {
                    tracker.note_pty_output_bytes(output_bytes, ctx);
                }
            });
            self.commit_tab_agent_status(tab_id, update);
        }

        if let Some(title) = pending_osc_title {
            let shell_exe = self.tab_session(tab_id).and_then(|tab| tab.shell_exe());
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let (prev_title, tab_cwd, initial_title) = store
                .tab(tab_id)
                .map(|t| (Some(t.title.clone()), t.cwd.clone(), t.initial_title.clone()))
                .unwrap_or((None, None, None));
            let next_title = normalize_shell_osc_title(
                &title,
                tab_cwd.as_deref(),
                initial_title.as_deref(),
                shell_exe.as_deref(),
            );
            if store.set_tab_title(tab_id, next_title).is_ok()
                && store.tab(tab_id).map(|t| t.title.as_str()) != prev_title.as_deref()
            {
                state_dirty = true;
                persist_needed = true;
            }
        }

        if persist_needed {
            self.schedule_state_persist();
        }
        if state_dirty {
            self.broadcast_state_snapshot();
        }
    }

    fn notify_tab_focus_changed(&self, tab_id: &str) {
        let Some(tab) = self.tab_session(tab_id) else {
            return;
        };
        let update = tab.update_agent_status(|tracker, ctx| {
            tracker.on_focus_changed(ctx.is_focused, ctx);
        });
        self.commit_tab_agent_status(tab_id, update);
    }

    fn notify_tab_pty_input(&self, tab_id: &str, data: &[u8]) {
        if !is_real_user_pty_input(data) {
            return;
        }
        let Some(tab) = self.tab_session(tab_id) else {
            return;
        };
        let update = tab.update_agent_status(|tracker, ctx| {
            tracker.on_pty_input(data, ctx);
        });
        self.commit_tab_agent_status(tab_id, update);
    }

    fn run_tab_status_timer_tick(&self, tab_id: &str) {
        if self.is_shutting_down() {
            return;
        }
        let Some(tab) = self.tab_session(tab_id) else {
            return;
        };
        let update = tab.update_agent_status(|tracker, ctx| {
            tracker.on_timer_tick(ctx);
        });
        self.commit_tab_agent_status(tab_id, update);
    }

    fn commit_tab_agent_status(&self, tab_id: &str, update: TabStatusUpdate) {
        self.reconcile_status_watchdog(tab_id, update.timer_hint);
        let (should_broadcast, tab_display_title, tab_cwd) = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let prev_semantic = store
                .tab(tab_id)
                .map(|t| (t.agent_status, t.runtime_status.clone()));
            let _ = store.set_tab_status(tab_id, update.status, update.runtime_status.clone());
            let should_broadcast = match prev_semantic {
                Some((prev_status, prev_runtime)) => {
                    prev_status != update.status
                        || !runtime_status_semantically_eq(&prev_runtime, &update.runtime_status)
                }
                None => false,
            };
            let (title, cwd) = store
                .tab(tab_id)
                .map(|t| (Some(t.display_title().to_string()), t.cwd.clone()))
                .unwrap_or((None, None));
            (should_broadcast, title, cwd)
        };
        if should_broadcast {
            self.broadcast_control(&ServerControl::TabStatus {
                tab_id: tab_id.to_string(),
                status: update.status,
                runtime_status: update.runtime_status,
            });
        }

        // Track 2: route confirmed semantic Agent & Task attention events through NotificationRouter.
        let (notif_cfg, lang) = {
            let cfg = self.config.lock().unwrap_or_else(|e| e.into_inner());
            (cfg.notifications.clone(), cfg.resolved_language())
        };
        let cwd_leaf = tab_cwd.as_deref().and_then(cwd_display_leaf);
        let agent_name = update.active_agent_name.as_deref().unwrap_or("Agent");
        let task_name = update.active_task_name.as_deref().unwrap_or("Task");

        let agent_ctx = NotificationContext {
            status: update.agent_event.map_or(TabAgentStatus::None, |e| e.status),
            category: AttentionCategory::Agent,
            name: agent_name,
            cwd_leaf,
            tab_display_title: tab_display_title.as_deref(),
            raw_osc_title: update.raw_osc_title.as_deref(),
            prompt_summary: update.prompt_summary.as_deref(),
            duration: update.duration,
            exit_code: update.exit_code,
        };
        let task_ctx = NotificationContext {
            status: update.task_event.map_or(TabAgentStatus::None, |e| e.status),
            category: AttentionCategory::Task,
            name: task_name,
            cwd_leaf,
            tab_display_title: tab_display_title.as_deref(),
            raw_osc_title: update.raw_osc_title.as_deref(),
            prompt_summary: update.prompt_summary.as_deref(),
            duration: update.duration,
            exit_code: update.exit_code,
        };

        let (agent_decision, task_decision) = {
            let mut router = self
                .notification_router
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let agent = router.on_transition(
                tab_id,
                update.agent_event,
                update.is_focused,
                &notif_cfg,
                &agent_ctx,
                lang,
            );
            let task = router.on_transition(
                tab_id,
                update.task_event,
                update.is_focused,
                &notif_cfg,
                &task_ctx,
                lang,
            );
            (agent, task)
        };

        for decision in [agent_decision, task_decision].into_iter().flatten() {
            {
                let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                let _ = store.set_tab_attention(tab_id, true);
            }
            self.broadcast_control(&ServerControl::TabAttention {
                tab_id: tab_id.to_string(),
                attention: true,
            });
            if let Some(target) = self.pick_single_notification_target() {
                target.enqueue_control(&ServerControl::DesktopNotification {
                    tab_id: decision.tab_id,
                    title: decision.payload.title,
                    body: decision.payload.body,
                    subtitle: decision.payload.subtitle,
                    slot_id: Some(decision.slot_id),
                    category: Some(decision.category.as_str().to_string()),
                });
            }
        }
    }

    fn reconcile_status_watchdog(&self, tab_id: &str, hint: TrackerTimerHint) {
        let delay = match hint {
            TrackerTimerHint::None => {
                self.abort_tab_status_watchdog(tab_id);
                return;
            }
            TrackerTimerHint::After(d) => d,
        };
        if self.is_shutting_down() {
            self.abort_tab_status_watchdog(tab_id);
            return;
        }

        let target_deadline = Instant::now() + delay;
        let mut map = self
            .tab_status_watchdogs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(tab_id)
            && !existing.handle.is_finished()
            && existing.deadline <= target_deadline + Duration::from_millis(5)
        {
            return;
        }
        if let Some(old) = map.remove(tab_id) {
            old.handle.abort();
        }
        let (Ok(rt), Some(mgr)) = (tokio::runtime::Handle::try_current(), self.self_weak.upgrade())
        else {
            return;
        };

        let generation = self.next_watchdog_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let tid = tab_id.to_string();
        let handle = rt.spawn(async move {
            tokio::select! {
                _ = mgr.shutdown_notified() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            {
                let mut watchdogs = mgr
                    .tab_status_watchdogs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if watchdogs
                    .get(&tid)
                    .is_some_and(|e| e.generation == generation)
                {
                    watchdogs.remove(&tid);
                } else {
                    return;
                }
            }
            mgr.run_tab_status_timer_tick(&tid);
        });
        map.insert(
            tab_id.to_string(),
            StatusWatchdogEntry {
                generation,
                deadline: target_deadline,
                handle: handle.abort_handle(),
            },
        );
    }

    fn abort_tab_status_watchdog(&self, tab_id: &str) {
        if let Some(entry) = self
            .tab_status_watchdogs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id)
        {
            entry.handle.abort();
        }
    }

    fn abort_all_status_watchdogs(&self) {
        let entries: Vec<StatusWatchdogEntry> = self
            .tab_status_watchdogs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in entries {
            entry.handle.abort();
        }
    }

    /// Selects the single most-recently-focused connected client to receive a `DesktopNotification`,
    /// regardless of which tab it is currently viewing (avoiding both duplicate popups and lost
    /// background code-agent alerts).
    fn pick_single_notification_target(&self) -> Option<ClientSender> {
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        clients
            .values()
            .filter(|c| c.hello_done && !c.sender.is_closed_or_evicted())
            .max_by_key(|c| (c.focused, c.last_focus_seq, c.is_local, c.id))
            .map(|c| c.sender.clone())
    }

    fn clear_tab_attention_if_set(&self, tab_id: &str) {
        let cleared = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            if store.tab(tab_id).is_some_and(|t| t.attention) {
                let _ = store.set_tab_attention(tab_id, false);
                true
            } else {
                false
            }
        };
        if cleared {
            self.broadcast_control(&ServerControl::TabAttention {
                tab_id: tab_id.to_string(),
                attention: false,
            });
        }
    }

    fn teardown_tab_session(&self, tab_id: &str) {
        self.abort_tab_status_watchdog(tab_id);
        self.notification_router
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_tab_removed(tab_id);
        self.cleared_watermarks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id);
        if let Some(handle) = self
            .tab_consumers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id)
        {
            handle.abort();
        }
        if let Some(tab) = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id)
            && let Some(pty) = tab.close_and_take_pty()
        {
            teardown_ptys_async(vec![pty]);
        }
    }

    fn clear_clients_viewing_tab(&self, tab_id: &str) {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        for c in clients.values_mut() {
            if c.viewed_tab_id.as_deref() == Some(tab_id) {
                c.viewed_tab_id = None;
            }
        }
    }

    fn clear_clients_viewing_workspace(&self, ws_id: &str, tab_ids: &[TabId]) {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        for c in clients.values_mut() {
            if c.viewed_workspace_id.as_deref() == Some(ws_id) {
                c.viewed_workspace_id = None;
            }
            if let Some(ref vt) = c.viewed_tab_id
                && tab_ids.iter().any(|tid| tid == vt)
            {
                c.viewed_tab_id = None;
            }
        }
    }

    fn is_user_history_sync_active(&self) -> bool {
        self.opts.user_history_sync || self.opts.user_history_override.is_some()
    }

    fn resolve_target_user_history_path(&self, shell_override: Option<&str>) -> Option<PathBuf> {
        if let Some(ref override_path) = self.opts.user_history_override {
            return Some(override_path.clone());
        }
        if !self.opts.user_history_sync {
            return None;
        }
        let cfg_shell = self.config().shell;
        let kind = resolve_effective_shell_kind(shell_override, cfg_shell.as_deref());
        resolve_user_shell_history_path(kind, &self.opts.history_dir)
    }

    fn prepare_tab_shell_history_for_spawn(
        &self,
        tab_id: &str,
        tab_dir: &Path,
        shell_override: Option<&str>,
        source_tab_id: Option<&str>,
        shell_max_entries: usize,
    ) -> PathBuf {
        let _guard = self
            .history_sync_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let hist_path = tab_dir.join("shell_history");
        let sync_active = self.is_user_history_sync_active();

        if hist_path.exists() {
            // Existing tab history (RestartTab / Dormant wake): flush post-watermark delta FIRST,
            // compact in place, preserve 0o600, then re-anchor watermark to compacted bytes.
            self.flush_tab_shell_history_to_user_locked(tab_id, shell_override);
            if let Err(e) = compact_shell_history(&hist_path, shell_max_entries) {
                tracing::warn!(
                    tab_id = %tab_id,
                    path = %hist_path.display(),
                    error = %e,
                    "failed to compact shell_history before PTY spawn"
                );
            }
            set_private_file_permissions(&hist_path);
            if (sync_active || tab_dir.join(HISTORY_WATERMARK_FILE).exists())
                && let Ok(raw) = fs::read(&hist_path)
            {
                if let Err(e) = write_history_watermark(tab_dir, &raw) {
                    tracing::warn!(
                        tab_id = %tab_id,
                        error = %e,
                        "failed to re-anchor shell history watermark after compaction"
                    );
                } else {
                    self.cleared_watermarks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(tab_id);
                }
            }
            return hist_path;
        }

        // First-time seeding for a new tab's `shell_history`.
        let mut combined: Vec<u8> = Vec::new();
        let mut seeded_from_user = false;
        if let Some(user_hist_path) = self.resolve_target_user_history_path(shell_override) {
            let user_tail = read_user_history_tail_raw(&user_hist_path, shell_max_entries);
            if !user_tail.is_empty() {
                combined.extend_from_slice(&user_tail);
                seeded_from_user = true;
            }
        }

        if let Some(src_id) = source_tab_id
            && src_id != tab_id
            && is_safe_tab_id(src_id)
        {
            let src_dir = self.opts.history_dir.join(src_id);
            let src_hist = src_dir.join("shell_history");
            if fs::symlink_metadata(&src_hist).is_ok_and(|m| m.is_file())
                && let Ok(src_raw) = fs::read(&src_hist)
            {
                let src_extra: &[u8] = if seeded_from_user {
                    let src_wm = read_history_watermark(&src_dir).or_else(|| {
                        self.cleared_watermarks
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(src_id)
                            .cloned()
                    });
                    trim_empty_edge_lines(extract_post_watermark_delta(&src_raw, src_wm.as_ref()))
                } else {
                    &src_raw
                };
                if !src_extra.is_empty() {
                    if !combined.is_empty() && !combined.ends_with(b"\n") {
                        combined.push(b'\n');
                    }
                    combined.extend_from_slice(src_extra);
                    if !combined.ends_with(b"\n") {
                        combined.push(b'\n');
                    }
                }
            }
        }

        if !combined.is_empty() {
            if let Err(e) = atomic_write_private_bytes(&hist_path, &combined) {
                tracing::warn!(
                    tab_id = %tab_id,
                    path = %hist_path.display(),
                    error = %e,
                    "failed to seed per-tab shell_history"
                );
            } else {
                if let Err(e) = compact_shell_history(&hist_path, shell_max_entries) {
                    tracing::warn!(
                        tab_id = %tab_id,
                        path = %hist_path.display(),
                        error = %e,
                        "failed to compact seeded shell_history"
                    );
                }
                set_private_file_permissions(&hist_path);
                if sync_active {
                    let final_raw = fs::read(&hist_path).unwrap_or(combined);
                    if let Err(e) = write_history_watermark(tab_dir, &final_raw) {
                        tracing::warn!(
                            tab_id = %tab_id,
                            error = %e,
                            "failed to write initial shell history watermark"
                        );
                    }
                }
            }
        } else if sync_active
            && let Err(e) = write_history_watermark(tab_dir, b"")
        {
            tracing::warn!(
                tab_id = %tab_id,
                error = %e,
                "failed to write empty shell history watermark"
            );
        }

        hist_path
    }

    /// Appends any new post-watermark raw bytes from `tab_id`'s `shell_history` to the host
    /// user's resolved shell history file (or `user_history_override`) and atomically advances
    /// `<tab_dir>/.history_watermark` so repeated flushes are strictly idempotent.
    pub fn flush_tab_shell_history_to_user(&self, tab_id: &str, shell_override: Option<&str>) {
        let _guard = self
            .history_sync_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.flush_tab_shell_history_to_user_locked(tab_id, shell_override);
    }

    fn flush_tab_shell_history_to_user_locked(&self, tab_id: &str, shell_override: Option<&str>) {
        if !is_safe_tab_id(tab_id) {
            return;
        }
        let Some(target_path) = self.resolve_target_user_history_path(shell_override) else {
            return;
        };
        let tab_dir = self.opts.history_dir.join(tab_id);
        let hist_path = tab_dir.join("shell_history");
        let Ok(meta) = fs::symlink_metadata(&hist_path) else {
            return;
        };
        if !meta.is_file() {
            return;
        }
        let Ok(raw) = fs::read(&hist_path) else {
            return;
        };
        if raw.is_empty() {
            return;
        }

        let watermark = read_history_watermark(&tab_dir).or_else(|| {
            self.cleared_watermarks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(tab_id)
                .cloned()
        });
        let delta_slice = extract_post_watermark_delta(&raw, watermark.as_ref());
        let delta = trim_empty_edge_lines(delta_slice);
        if delta.is_empty() {
            return;
        }

        if let Err(e) = append_raw_history_delta(&target_path, delta) {
            tracing::warn!(
                tab_id = %tab_id,
                target = %target_path.display(),
                error = %e,
                "failed to append tab shell_history delta to user history"
            );
            return;
        }

        self.cleared_watermarks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tab_id.to_string(), (raw.len(), extract_tail_anchor(&raw).to_vec()));
        if let Err(e) = write_history_watermark(&tab_dir, &raw) {
            tracing::warn!(
                tab_id = %tab_id,
                error = %e,
                "failed to update shell history watermark after flush"
            );
        }
    }

    fn reanchor_tab_shell_history_watermarks(&self, tab_ids: &[TabId]) {
        let _guard = self
            .history_sync_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let sync_active = self.is_user_history_sync_active();
        for tid in tab_ids {
            if !is_safe_tab_id(tid) {
                continue;
            }
            let tab_dir = self.opts.history_dir.join(tid);
            let hist_path = tab_dir.join("shell_history");
            if !fs::symlink_metadata(&hist_path).is_ok_and(|m| m.is_file()) {
                continue;
            }
            set_private_file_permissions(&hist_path);
            if (sync_active || tab_dir.join(HISTORY_WATERMARK_FILE).exists())
                && let Ok(raw) = fs::read(&hist_path)
                && let Err(e) = write_history_watermark(&tab_dir, &raw)
            {
                tracing::warn!(
                    tab_id = %tid,
                    error = %e,
                    "failed to re-anchor shell history watermark after shutdown compaction"
                );
            }
        }
    }

    fn theme_extra_dirs(&self) -> Vec<PathBuf> {
        self.opts
            .config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| vec![p.join("themes")])
            .unwrap_or_default()
    }

    fn resolve_vt_theme(&self, cfg: &Config) -> ThemeColors {
        let is_dark = self.is_dark.load(Ordering::Acquire);
        let extra_dirs = self.theme_extra_dirs();
        let theme = resolve_theme_spec(&cfg.theme, is_dark, &extra_dirs);
        ghostty_theme_to_vt(&theme)
    }

    fn resolve_web_theme_with_mode(&self, cfg: &Config, is_dark: bool) -> WebThemePayload {
        let extra_dirs = self.theme_extra_dirs();
        let theme = resolve_theme_spec(&cfg.theme, is_dark, &extra_dirs);
        theme.to_web_payload(&theme.name)
    }

    /// Resolves `cfg.theme` into a serializable [`WebThemePayload`] using the active host appearance.
    pub fn resolve_web_theme(&self, cfg: &Config) -> WebThemePayload {
        let is_dark = self.is_dark.load(Ordering::Acquire);
        self.resolve_web_theme_with_mode(cfg, is_dark)
    }

    /// Resolves the server's currently active configuration theme into a [`WebThemePayload`].
    pub fn current_web_theme(&self) -> WebThemePayload {
        let cfg = self.config();
        self.resolve_web_theme(&cfg)
    }

    fn set_active_workspace_id(&self, ws_id: Option<WorkspaceId>) {
        let mut active = self
            .active_workspace_id
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *active != ws_id {
            *active = ws_id;
            self.mark_state_dirty();
        }
    }

    fn mark_state_dirty(&self) {
        self.state_version.fetch_add(1, Ordering::Release);
    }

    fn schedule_state_persist(&self) {
        self.mark_state_dirty();
        self.history_writer.schedule_state_save();
    }

    fn persist_state_now(&self) {
        let _save_guard = self
            .state_save_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let path = self.state_path();
        let target_ver = self.state_version.load(Ordering::Acquire);
        if self.persisted_state_version.load(Ordering::Acquire) >= target_ver && path.exists() {
            return;
        }
        let store_snapshot = {
            self.store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        };
        let active_ws = {
            let active = self
                .active_workspace_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            active
                .filter(|id| store_snapshot.workspace(id).is_some())
                .or_else(|| store_snapshot.workspaces().first().map(|w| w.id.clone()))
        };
        if let Err(e) = store_snapshot.save_all_state(&path, active_ws.as_deref()) {
            tracing::warn!(error = %e, path = %path.display(), "failed to persist state.json");
        } else {
            self.persisted_state_version
                .store(target_ver, Ordering::Release);
        }
    }

    /// Samples foreground process CWD from a live PTY (macOS `proc_pidinfo`) off-lock and
    /// updates `WorkspaceStore` ONLY when the OS CWD actually changed since baseline or no
    /// CWD (e.g. OSC 7) has been recorded yet — preventing unchanged local shell CWD from
    /// clobbering OSC 7 updates and never emitting unsolicited `StateSnapshot` frames on attach.
    fn sample_tab_foreground_cwd(&self, tab_id: &str, throttled: bool) -> bool {
        let Some(tab) = self.tab_session(tab_id) else {
            return false;
        };
        if throttled && !tab.should_sample_cwd(CWD_SAMPLE_MIN_INTERVAL) {
            return false;
        }
        let Some(cwd_path) = tab.foreground_cwd() else {
            return false;
        };
        let os_cwd_changed = tab.record_sampled_os_cwd(cwd_path.clone());
        let cwd_str = cwd_path.to_string_lossy().into_owned();
        if cwd_str.is_empty() {
            return false;
        }
        let updated = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let existing = store.tab(tab_id).and_then(|t| t.cwd.as_deref());
            if (os_cwd_changed || existing.is_none()) && existing != Some(cwd_str.as_str()) {
                store.set_tab_cwd(tab_id, Some(cwd_str)).is_ok()
            } else {
                false
            }
        };
        if updated {
            self.schedule_state_persist();
        }
        updated
    }

    fn client_sender(&self, client_id: u64) -> Option<ClientSender> {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client_id)
            .map(|c| c.sender.clone())
    }

    fn send_control_to(&self, client_id: u64, msg: &ServerControl) {
        if let Some(sender) = self.client_sender(client_id) {
            sender.enqueue_control(msg);
        }
    }

    fn send_error_to(&self, client_id: u64, code: &str, message: impl Into<String>) {
        self.send_control_to(
            client_id,
            &ServerControl::Error {
                code: code.to_string(),
                message: message.into(),
            },
        );
    }

    fn send_state_snapshot_to(&self, client_id: u64) {
        let (workspaces, tabs, tab_sizes) = self.workspaces_snapshot();
        let active_workspace_id = self.active_workspace_id();
        let closed_tab_count = self.closed_tab_count();
        self.send_control_to(
            client_id,
            &ServerControl::StateSnapshot {
                workspaces,
                tabs,
                tab_sizes,
                active_workspace_id,
                closed_tab_count,
            },
        );
    }

    fn broadcast_control(&self, msg: &ServerControl) {
        let senders: Vec<ClientSender> = self
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|c| c.hello_done)
            .map(|c| c.sender.clone())
            .collect();
        for sender in senders {
            sender.enqueue_control(msg);
        }
    }

    fn broadcast_remote_tunnel_status(&self, state: &RemoteTunnelState, logs: &[TunnelLogEntry]) {
        let msg = ServerControl::RemoteTunnelStatus {
            state: state.clone(),
            logs: logs.to_vec(),
        };
        let senders: Vec<ClientSender> = self
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|c| c.hello_done && c.is_local)
            .map(|c| c.sender.clone())
            .collect();
        for sender in senders {
            sender.enqueue_control(&msg);
        }
    }

    fn broadcast_history_encryption_status(&self, paused: bool) {
        let msg = ServerControl::HistoryEncryptionStatus { paused };
        let senders: Vec<ClientSender> = self
            .clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|c| c.hello_done && c.kind.is_desktop())
            .map(|c| c.sender.clone())
            .collect();
        for sender in senders {
            sender.enqueue_control(&msg);
        }
    }

    fn broadcast_state_snapshot(&self) {
        let (workspaces, tabs, tab_sizes) = self.workspaces_snapshot();
        let active_workspace_id = self.active_workspace_id();
        let closed_tab_count = self.closed_tab_count();
        self.broadcast_control(&ServerControl::StateSnapshot {
            workspaces,
            tabs,
            tab_sizes,
            active_workspace_id,
            closed_tab_count,
        });
    }
}

/// Compares all client-visible semantic fields of [`PaneRuntimeStatus`], ignoring noisy
/// per-chunk `output_bytes_per_sec` jitter so streaming PTY output only broadcasts `TabStatus`
/// when `high_output` or another semantic field actually transitions.
fn runtime_status_semantically_eq(a: &PaneRuntimeStatus, b: &PaneRuntimeStatus) -> bool {
    a.shell_state == b.shell_state
        && a.foreground_process == b.foreground_process
        && a.foreground_pgid == b.foreground_pgid
        && a.foreground_is_child == b.foreground_is_child
        && a.high_output == b.high_output
        && a.last_exit_code == b.last_exit_code
        && a.active_agent_name == b.active_agent_name
        && a.task_state == b.task_state
        && a.task_name == b.task_name
        && a.task_progress == b.task_progress
}

fn sanitize_custom_title(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
        || trimmed.chars().count() > MAX_SSH_HOST_TITLE_CHARS
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn sanitize_initial_command(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() > MAX_SSH_HOST_COMMAND_BYTES
        || trimmed.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
    {
        tracing::warn!(
            len = trimmed.len(),
            "rejecting unsafe or oversized initial_command"
        );
        return None;
    }
    Some(trimmed.to_string())
}

fn resolve_default_home_cwd() -> Option<String> {
    dorat_core::user_home_dir().map(|p| p.to_string_lossy().into_owned())
}

fn new_initial_workspace_store() -> (WorkspaceStore, WorkspaceId) {
    let mut fresh_store = WorkspaceStore::new_empty();
    let default_cwd = resolve_default_home_cwd();
    let (ws_id, _tab_id) = fresh_store.create_workspace_with_cwd(
        None,
        DEFAULT_WORKSPACE_COLOR.to_string(),
        DEFAULT_WORKSPACE_ICON_ID.to_string(),
        default_cwd,
    );
    (fresh_store, ws_id)
}

fn resolve_effective_shell_kind(shell_override: Option<&str>, cfg_shell: Option<&str>) -> ShellKind {
    let raw_shell = shell_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| cfg_shell.map(str::trim).filter(|s| !s.is_empty()))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            #[cfg(windows)]
            {
                dorat_pty::shell_hook::resolve_windows_default_shell()
            }
            #[cfg(not(windows))]
            {
                std::env::var("SHELL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "/bin/sh".to_string())
            }
        });

    #[cfg(windows)]
    let exe = dorat_pty::shell_hook::split_windows_command_line(&raw_shell).0;
    #[cfg(not(windows))]
    let exe = raw_shell;

    detect_shell_kind(&exe)
}

fn set_private_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn atomic_write_private_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dorat-history");

    let pid = std::process::id();
    let base_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    let mut created: Option<(PathBuf, fs::File)> = None;
    for attempt in 0u64..32 {
        let suffix = base_ns.wrapping_add(attempt.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{suffix:016x}"));
        let mut oo = OpenOptions::new();
        oo.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            oo.mode(0o600);
        }
        match oo.open(&tmp_path) {
            Ok(file) => {
                created = Some((tmp_path, file));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }

    let (tmp_path, mut file) = created.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to create unique temporary history file",
        )
    })?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    set_private_file_permissions(&tmp_path);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    set_private_file_permissions(path);
    Ok(())
}

fn strip_trailing_cr(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

fn extract_tail_anchor(raw: &[u8]) -> &[u8] {
    raw.split(|&b| b == b'\n')
        .rev()
        .map(strip_trailing_cr)
        .find(|line| !line.is_empty())
        .unwrap_or(b"")
}

fn write_history_watermark(tab_dir: &Path, raw_hist: &[u8]) -> io::Result<()> {
    let anchor = extract_tail_anchor(raw_hist);
    let len_str = raw_hist.len().to_string();
    let mut buf = Vec::with_capacity(len_str.len() + 1 + anchor.len());
    buf.extend_from_slice(len_str.as_bytes());
    buf.push(b'\n');
    buf.extend_from_slice(anchor);
    atomic_write_private_bytes(&tab_dir.join(HISTORY_WATERMARK_FILE), &buf)
}

fn read_history_watermark(tab_dir: &Path) -> Option<(usize, Vec<u8>)> {
    let bytes = fs::read(tab_dir.join(HISTORY_WATERMARK_FILE)).ok()?;
    let nl = bytes.iter().position(|&b| b == b'\n')?;
    let offset = std::str::from_utf8(&bytes[..nl])
        .ok()?
        .trim()
        .parse::<usize>()
        .ok()?;
    let anchor = strip_trailing_cr(&bytes[nl + 1..]).to_vec();
    Some((offset, anchor))
}

fn find_bytes_after_last_matching_line<'a>(raw: &'a [u8], anchor: &[u8]) -> Option<&'a [u8]> {
    if anchor.is_empty() {
        return None;
    }
    let mut end = raw.len();
    loop {
        let line_start = raw[..end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|pos| pos + 1)
            .unwrap_or(0);
        let line = strip_trailing_cr(&raw[line_start..end]);
        if line == anchor {
            let after = if end < raw.len() && raw[end] == b'\n' {
                end + 1
            } else {
                end
            };
            return Some(&raw[after..]);
        }
        if line_start == 0 {
            return None;
        }
        end = line_start - 1;
    }
}

fn extract_post_watermark_delta<'a>(
    raw: &'a [u8],
    watermark: Option<&(usize, Vec<u8>)>,
) -> &'a [u8] {
    let Some((offset, tail_anchor)) = watermark else {
        return raw;
    };
    let offset = *offset;
    if raw.len() >= offset && extract_tail_anchor(&raw[..offset]) == tail_anchor.as_slice() {
        return &raw[offset..];
    }
    if tail_anchor.is_empty() {
        return if offset == 0 { raw } else { b"" };
    }
    find_bytes_after_last_matching_line(raw, tail_anchor).unwrap_or(b"")
}

fn trim_empty_edge_lines(mut bytes: &[u8]) -> &[u8] {
    while let Some(pos) = bytes.iter().position(|&b| b == b'\n') {
        let line = strip_trailing_cr(&bytes[..pos]);
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            bytes = &bytes[pos + 1..];
        } else {
            break;
        }
    }
    loop {
        let line_start = bytes
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|pos| pos + 1)
            .unwrap_or(0);
        let line = strip_trailing_cr(&bytes[line_start..]);
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            if line_start == 0 {
                return b"";
            }
            bytes = &bytes[..line_start - 1];
        } else {
            break;
        }
    }
    bytes
}

fn zsh_extended_command_slice(entry: &[u8]) -> Option<&[u8]> {
    let rest = entry.strip_prefix(b": ")?;
    let mut i = 0;
    while i < rest.len() && rest[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i >= rest.len() || rest[i] != b':' {
        return None;
    }
    i += 1;
    let dur_start = i;
    while i < rest.len() && rest[i].is_ascii_digit() {
        i += 1;
    }
    if i == dur_start || i >= rest.len() || rest[i] != b';' {
        return None;
    }
    Some(&rest[i + 1..])
}

fn extract_history_tail_raw(raw: &[u8], max_entries: usize) -> Vec<u8> {
    if raw.is_empty() || max_entries == 0 {
        return Vec::new();
    }
    let body = raw.strip_suffix(b"\n").unwrap_or(raw);
    let lines: Vec<&[u8]> = body.split(|&b| b == b'\n').collect();
    let mut entries: Vec<Vec<u8>> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            i += 1;
            continue;
        }
        if zsh_extended_command_slice(line).is_some() {
            let mut entry = line.to_vec();
            let mut prev_ended_with_backslash = strip_trailing_cr(line).ends_with(b"\\");
            i += 1;
            while i < lines.len() {
                let next = lines[i];
                if !prev_ended_with_backslash && zsh_extended_command_slice(next).is_some() {
                    break;
                }
                if !prev_ended_with_backslash && next.iter().all(|b| b.is_ascii_whitespace()) {
                    i += 1;
                    continue;
                }
                entry.push(b'\n');
                entry.extend_from_slice(next);
                prev_ended_with_backslash = strip_trailing_cr(next).ends_with(b"\\");
                i += 1;
            }
            entries.push(entry);
        } else {
            entries.push(line.to_vec());
            i += 1;
        }
    }

    let start = entries.len().saturating_sub(max_entries);
    let kept = &entries[start..];
    let total_len: usize = kept.iter().map(|e| e.len() + 1).sum();
    let mut out = Vec::with_capacity(total_len);
    for entry in kept {
        out.extend_from_slice(entry);
        out.push(b'\n');
    }
    out
}

fn read_user_history_tail_raw(path: &Path, max_entries: usize) -> Vec<u8> {
    if max_entries == 0 {
        return Vec::new();
    }
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() == 0 {
        return Vec::new();
    }

    let mut raw = Vec::new();
    let truncated_head = if meta.len() > MAX_USER_HISTORY_SEED_BYTES {
        let start = meta.len() - MAX_USER_HISTORY_SEED_BYTES;
        if file.seek(SeekFrom::Start(start)).is_err() {
            return Vec::new();
        }
        true
    } else {
        false
    };
    if file.read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    let slice: &[u8] = if truncated_head {
        match raw.iter().position(|&b| b == b'\n') {
            Some(pos) => &raw[pos + 1..],
            None => &raw,
        }
    } else {
        &raw
    };
    extract_history_tail_raw(slice, max_entries)
}

fn append_raw_history_delta(target_path: &Path, delta: &[u8]) -> io::Result<()> {
    if delta.is_empty() {
        return Ok(());
    }
    if let Some(parent) = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }

    let existed = target_path.exists();
    let mut oo = OpenOptions::new();
    oo.create(true).read(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        oo.mode(0o600);
    }
    let mut file = oo.open(target_path)?;

    let mut needs_leading_newline = false;
    let file_len = file.metadata()?.len();
    if file_len > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last_byte = [0u8; 1];
        if file.read_exact(&mut last_byte).is_ok() && last_byte[0] != b'\n' {
            needs_leading_newline = true;
        }
    }

    let mut payload = Vec::with_capacity(delta.len() + 2);
    if needs_leading_newline {
        payload.push(b'\n');
    }
    payload.extend_from_slice(delta);
    payload.push(b'\n');

    file.write_all(&payload)?;
    file.flush()?;

    if !existed {
        set_private_file_permissions(target_path);
    }
    Ok(())
}

fn split_exe_suffix(name: &str) -> (&str, bool) {
    if name.len() >= 4
        && let Some(suffix) = name.get(name.len() - 4..)
        && suffix.eq_ignore_ascii_case(".exe")
    {
        (&name[..name.len() - 4], true)
    } else {
        (name, false)
    }
}

/// Returns `true` when a Windows ConPTY OSC 0/2 title is a default console-host / shell
/// executable reset title for `shell_exe` (for example `C:\WINDOWS\System32\...\powershell.exe`,
/// `pwsh.exe`, `Administrator: Windows PowerShell`, or `Command Prompt`), so it can be treated as
/// a clear that restores the tab's directory title instead of overwriting it.
pub fn is_windows_default_shell_osc_title(raw_title: &str, shell_exe: Option<&str>) -> bool {
    let Some(exe) = shell_exe.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let mut stripped = raw_title.trim();
    if stripped
        .get(..14)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("administrator:"))
    {
        stripped = stripped[14..].trim_start();
    }
    if stripped.is_empty() {
        return false;
    }

    let exe_norm = exe.replace('/', "\\");
    let title_norm = stripped.replace('/', "\\");
    if title_norm.eq_ignore_ascii_case(&exe_norm) {
        return true;
    }

    let exe_filename = exe_norm
        .rsplit('\\')
        .next()
        .unwrap_or(&exe_norm)
        .to_ascii_lowercase();
    let (exe_stem, _) = split_exe_suffix(&exe_filename);
    if exe_stem.is_empty() {
        return false;
    }

    let title_bytes = title_norm.as_bytes();
    let is_windows_drive_path = title_bytes.len() >= 3
        && title_bytes[0].is_ascii_alphabetic()
        && title_bytes[1] == b':'
        && title_bytes[2] == b'\\';
    if is_windows_drive_path {
        let title_filename = title_norm.rsplit('\\').next().unwrap_or("");
        let (title_stem, _) = split_exe_suffix(title_filename);
        if title_stem.eq_ignore_ascii_case(exe_stem) {
            return true;
        }
    } else if !title_norm.contains('\\') {
        let (title_stem, has_exe) = split_exe_suffix(&title_norm);
        if has_exe && title_stem.eq_ignore_ascii_case(exe_stem) {
            return true;
        }
    }

    let title_lower = title_norm.to_ascii_lowercase();
    if matches!(exe_stem, "powershell" | "pwsh") && title_lower == "windows powershell" {
        return true;
    }
    if exe_stem == "cmd" && title_lower == "command prompt" {
        return true;
    }

    false
}

fn is_windows_drive_path_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

fn is_home_tilde_root(s: &str) -> bool {
    s == "~" || s == "~/" || s == "~\\"
}

fn is_explicit_path_prefix(s: &str) -> bool {
    s.starts_with('/')
        || s.starts_with("~/")
        || s.starts_with("~\\")
        || is_windows_drive_path_prefix(s)
}

fn extract_shell_path_candidate(trimmed: &str) -> Option<&str> {
    if trimmed.contains("://") {
        return None;
    }
    if is_home_tilde_root(trimmed) || is_explicit_path_prefix(trimmed) {
        return Some(trimmed);
    }
    let colon = trimmed.find(':')?;
    let prefix = &trimmed[..colon];
    let at = prefix.find('@')?;
    let user = &prefix[..at];
    let host = &prefix[at + 1..];
    if user.is_empty() || host.is_empty() || prefix.chars().any(char::is_whitespace) {
        return None;
    }
    let rhs = trimmed[colon + 1..].trim_start();
    if rhs.contains("://") {
        return None;
    }
    if is_home_tilde_root(rhs) || is_explicit_path_prefix(rhs) {
        Some(rhs)
    } else {
        None
    }
}

/// Normalizes a raw OSC 0/2 shell title before storing it on a tab:
/// - Windows default console-host / shell executable titles (e.g. `C:\...\pwsh.exe`) return `""`
///   so `WorkspaceStore::set_tab_title` restores the tab's directory title.
/// - Path-like shell titles (`~`, `/a/b`, `~/a/b`, `C:\a\b`, `user@host:/a/b`) are condensed to
///   their display leaf via `cwd_display_leaf`, preserving creation deduplication suffixes
///   (e.g. `dorat-1`) while still in the creation directory.
/// - Non-path titles (URLs, branch names like `feat/ui`, apps like `Claude Code`, `vim Cargo.toml`,
///   `codex`) are preserved intact.
pub fn normalize_shell_osc_title(
    raw_title: &str,
    tab_cwd: Option<&str>,
    initial_title: Option<&str>,
    shell_exe: Option<&str>,
) -> String {
    if is_windows_default_shell_osc_title(raw_title, shell_exe) {
        return String::new();
    }
    let trimmed = raw_title.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let Some(path_part) = extract_shell_path_candidate(trimmed) else {
        return trimmed.to_string();
    };

    let leaf_opt = if is_home_tilde_root(path_part) {
        tab_cwd.and_then(cwd_display_leaf)
    } else {
        cwd_display_leaf(path_part)
    };

    let Some(leaf) = leaf_opt else {
        return if is_home_tilde_root(path_part) {
            "~".to_string()
        } else {
            trimmed.to_string()
        };
    };

    if let Some(init) = initial_title.map(str::trim).filter(|s| !s.is_empty())
        && tab_cwd.and_then(cwd_display_leaf) == Some(leaf)
    {
        let is_numeric_dedup = init == leaf
            || init
                .strip_prefix(leaf)
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|num| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()));
        if is_numeric_dedup {
            return init.to_string();
        }
    }

    leaf.to_string()
}

/// Selects the wake sequence emitted when reviving a dormant tab whose saved cursor sits at
/// `cursor_x` with `row_prefix_before_cursor` immediately to the left of the cursor.
///
/// - Cursor already at column 0: emits nothing (`b""`).
/// - Whitespace-only prefix or recognizable idle shell prompt: clears the dead prompt line in
///   place (`b"\r\x1b[2K"`) so the newly spawned shell draws a single prompt on that row without
///   inserting a phantom blank line.
/// - Partial / non-prompt output: emits `b"\r\n"` so the line is preserved above the new shell.
pub fn dormant_wake_prefix(cursor_x: u16, row_prefix_before_cursor: &str) -> &'static [u8] {
    if cursor_x == 0 {
        return b"";
    }
    if row_prefix_before_cursor.trim().is_empty()
        || is_likely_idle_shell_prompt(row_prefix_before_cursor)
    {
        b"\r\x1b[2K"
    } else {
        b"\r\n"
    }
}

fn is_likely_idle_shell_prompt(row_prefix_before_cursor: &str) -> bool {
    let trimmed = row_prefix_before_cursor.trim_end();
    if trimmed.is_empty() {
        return true;
    }
    let has_trailing_ws = row_prefix_before_cursor.len() > trimmed.len();
    if has_trailing_ws {
        match trimmed.chars().next_back() {
            Some('>') => return !is_html_xml_tag_suffix(trimmed),
            Some('%') => {
                let before_pct = trimmed[..trimmed.len() - 1].chars().next_back();
                return !before_pct.is_some_and(|c| c.is_ascii_digit());
            }
            Some('$' | '#' | '❯' | '➜' | 'λ' | '»' | '›') => return true,
            _ => {}
        }
    }

    // Windows cmd.exe drive prompt without trailing space (e.g. `C:\Users\alice>`).
    let bytes = trimmed.as_bytes();
    bytes.len() >= 4
        && bytes[0].is_ascii_alphabetic()
        && &bytes[1..3] == b":\\"
        && trimmed.ends_with('>')
        && !trimmed[..trimmed.len() - 1].contains('>')
}

fn is_html_xml_tag_suffix(trimmed: &str) -> bool {
    if trimmed.ends_with("/>") {
        return true;
    }
    if let Some(lt_idx) = trimmed.rfind('<') {
        let tail = &trimmed[lt_idx..];
        if tail.starts_with("</") || !tail.chars().any(char::is_whitespace) {
            return true;
        }
    }
    false
}

fn ensure_and_validate_remote_password(
    config_path: &Path,
    cfg: &mut Config,
) -> Result<bool, String> {
    let mut populated = false;
    if cfg.remote.password.is_empty() {
        match ensure_remote_password_populated(config_path, cfg) {
            Ok(changed) => populated = changed,
            Err(ConfigWriteError::SyntaxError(_)) => {
                return Err(
                    "config.toml has a TOML syntax error; fix config.toml and set remote.password manually"
                        .to_string(),
                );
            }
            Err(ConfigWriteError::Io(err)) => {
                let msg = if err.kind() == io::ErrorKind::PermissionDenied {
                    "config.toml is read-only or not writable; set remote.password manually"
                } else {
                    "config.toml is not writable; set remote.password manually"
                };
                return Err(msg.to_string());
            }
        }
    }
    if let Err(err) = validate_password_strength(&cfg.remote.password) {
        return Err(err.to_string());
    }
    Ok(populated)
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn sanitize_tunnel_log_message(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_TUNNEL_LOG_MESSAGE_CHARS));
    let mut char_count = 0usize;
    let mut prev_space = false;
    for ch in raw.chars() {
        let mapped = if ch == '\r' || ch == '\n' || ch == '\t' || ch.is_control() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if cleaned.is_empty() || prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if char_count >= MAX_TUNNEL_LOG_MESSAGE_CHARS {
            break;
        }
        cleaned.push(mapped);
        char_count += 1;
    }
    while cleaned.ends_with(' ') {
        cleaned.pop();
    }
    cleaned
}

fn push_tunnel_log_entry(logs: &mut VecDeque<TunnelLogEntry>, mut entry: TunnelLogEntry) {
    entry.message = sanitize_tunnel_log_message(&entry.message);
    while logs.len() >= MAX_TUNNEL_LOG_ENTRIES {
        logs.pop_front();
    }
    logs.push_back(entry);
}

fn backup_corrupt_state_file(state_path: &Path) -> Option<PathBuf> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let parent = state_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for attempt in 0u32..32 {
        let name = if attempt == 0 {
            format!("state.json.corrupt.{ts}")
        } else {
            format!("state.json.corrupt.{ts}.{attempt}")
        };
        let candidate = parent.join(name);
        if candidate.exists() {
            continue;
        }
        if std::fs::rename(state_path, &candidate).is_ok() {
            return Some(candidate);
        }
    }
    let _ = std::fs::remove_file(state_path);
    None
}

fn generate_server_instance_id() -> String {
    let mut bytes = [0u8; 16];
    if let Err(e) = getrandom::fill(&mut bytes) {
        tracing::warn!(
            error = %e,
            "getrandom failed while generating server_instance_id; using fallback entropy"
        );
        static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid = std::process::id() as u64;
        let hi = (nanos as u64) ^ pid.rotate_left(17) ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let lo = ((nanos >> 64) as u64) ^ seq.rotate_left(29) ^ 0x517c_c1b7_2722_0a95;
        bytes[..8].copy_from_slice(&hi.to_le_bytes());
        bytes[8..].copy_from_slice(&lo.to_le_bytes());
    }
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn teardown_ptys_async(ptys: Vec<Arc<PtyHandle>>) {
    // Unblock any `dorat-ptywr-*` thread currently blocked in `write_all()` immediately.
    for pty in &ptys {
        pty.shutdown();
    }
    let cleanup = move || {
        for pty in ptys {
            if Arc::strong_count(&pty) > 1 {
                let _ = pty.kill();
            }
            drop(pty);
        }
    };
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn_blocking(cleanup);
    } else {
        let _ = std::thread::Builder::new()
            .name("dorat-pty-kill".to_string())
            .spawn(cleanup);
    }
}

fn resolve_history_write_mode(
    history_enabled: bool,
    encrypt_scrollback: bool,
    provider: &HistoryCipherProvider,
) -> crate::history::HistoryWriteMode {
    if !history_enabled {
        return crate::history::HistoryWriteMode::Disabled;
    }
    if !encrypt_scrollback {
        return crate::history::HistoryWriteMode::Plaintext;
    }
    match provider.get_or_create() {
        Ok(c) => crate::history::HistoryWriteMode::Encrypted(c),
        Err(e) => {
            tracing::error!(
                error = %e,
                "scrollback encryption enabled but key initialization failed; pausing disk history persistence fail-closed (refusing plaintext fallback)"
            );
            crate::history::HistoryWriteMode::EncryptionUnavailable
        }
    }
}

fn detect_local_hostname() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let s = String::from_utf8_lossy(&buf[..end]).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
        None
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}
