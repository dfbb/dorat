mod config_reload;
mod control;
mod sessions;
mod tab_status;
mod workspaces;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dorat_core::attachment::AttachmentStore;
use dorat_core::config::{
    Config, ConfigWriteError, RemoteConfig, default_config_path, effective_scrollback_max_bytes,
    ensure_remote_password_populated, load_config_lenient,
};
use dorat_core::history_crypto::{HistoryCipherProvider, HistoryKeyStore, KeyStoreMode};
use dorat_core::history_format::is_safe_tab_id;
use dorat_core::icons::DEFAULT_WORKSPACE_ICON_ID;
use dorat_core::protocol::{RemoteTunnelState, ServerControl, TabGridSize, TunnelLogEntry};
use dorat_core::remote_store::load_or_create_fixed_url_identity;
use dorat_core::security::{AuthGuard, TrustedProxy, validate_password_strength};
use dorat_core::workspace::{TabId, TabMeta, WorkspaceId, WorkspaceStore};
use dorat_pty::PtyHandle;
use dorat_tunnel::{QuickTunnelHandle, TunnelEvent, TunnelOrigin, spawn_quick_tunnel};
use tokio::sync::{Mutex as TokioMutex, Notify, Semaphore, watch};

use crate::ServerError;
use crate::agent_status::notifications::NotificationRouter;
use crate::announcement::AnnouncementChannels;
use crate::client_hub::ClientHub;
use crate::client_outbound::{MAX_GLOBAL_SNAPSHOT_BYTES, SnapshotBudget};
use crate::closed_tabs::ClosedLocalTabs;
use crate::history::{CaptureCallback, CaptureOutcome, HistoryWriter, StateSaveCallback};
use crate::http::{RemoteHttpHandle, ServerTunnelOrigin, spawn_remote_http};
use crate::remote_access::{
    EnsuredPassword, RemoteAccessCoordinator, RemoteAccessHost, RemoteAccessOptions,
    RemoteAccessPorts, RemoteAccessSpec,
};
use crate::session::{IDLE_COMPRESS_AFTER, TabSession};
use crate::shell_history_sync::ShellHistorySync;

use self::config_reload::ConfigWatcherHandle;
pub use self::sessions::{
    dormant_wake_prefix, is_windows_default_shell_osc_title, normalize_shell_osc_title,
};
use self::tab_status::StatusWatchdogEntry;

const DEFAULT_WORKSPACE_COLOR: &str = "#89b4fa";
const DEFAULT_CELL_W_PX: u32 = 8;
const DEFAULT_CELL_H_PX: u32 = 16;
const CONFIG_RELOAD_DEBOUNCE: Duration = Duration::from_millis(200);
const CWD_SAMPLE_MIN_INTERVAL: Duration = Duration::from_secs(1);
const PTY_COALESCE_MAX_BYTES: usize = 64 * 1024;
const RESTART_DIVIDER: &[u8] = b"\r\n--- Process restarted ---\r\n";
const REMOTE_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const REMOTE_SHUTDOWN_DRAIN_POLL: Duration = Duration::from_millis(10);
/// Fallback delay before injecting a tab's `initial_command` if the shell does not emit `OSC 133;A`.
pub const DEFAULT_INITIAL_COMMAND_FALLBACK_DELAY: Duration = Duration::from_millis(600);
const MAX_CONCURRENT_ATTACHMENT_UPLOADS: usize = 4;
const ATTACHMENT_SEMAPHORE_TIMEOUT: Duration = Duration::from_secs(10);

/// Injectable factory spawning a persistent Cloudflare Quick Tunnel supervisor.
///
/// Production code defaults to [`dorat_tunnel::spawn_quick_tunnel`].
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

struct ManagerRemoteHost(Weak<ServerManager>);

impl RemoteAccessHost for ManagerRemoteHost {
    fn ensure_remote_password(&self, configured_password: &str) -> Result<EnsuredPassword, String> {
        let mgr = self
            .0
            .upgrade()
            .ok_or_else(|| "server manager dropped".to_string())?;
        let mut cfg = mgr.config();
        cfg.remote.password = configured_password.to_string();
        let auto_populated = ensure_and_validate_remote_password(&mgr.opts.config_path, &mut cfg)?;
        Ok(EnsuredPassword {
            password: cfg.remote.password,
            auto_populated,
        })
    }

    fn load_or_create_identity(&self) -> Result<dorat_core::fixed_url::FixedUrlIdentity, String> {
        let mgr = self
            .0
            .upgrade()
            .ok_or_else(|| "server manager dropped".to_string())?;
        load_or_create_fixed_url_identity(&mgr.opts.state_dir)
            .map_err(|e| dorat_tunnel::sanitize_log_message(&e.to_string()))
    }

    fn bind_http(
        &self,
        port: u16,
        password: &str,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteHttpHandle, String>> + Send + '_>> {
        let weak = Weak::clone(&self.0);
        let password = password.to_string();
        Box::pin(async move {
            let mgr = weak
                .upgrade()
                .ok_or_else(|| "server manager dropped".to_string())?;
            let cfg = RemoteConfig {
                enabled: true,
                port,
                password,
                ..RemoteConfig::default()
            };
            spawn_remote_http(&cfg, mgr)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn make_tunnel_origin(
        &self,
        shutdown_rx: watch::Receiver<bool>,
        shutting_down: Arc<AtomicBool>,
    ) -> Arc<dyn TunnelOrigin> {
        let mgr = self.0.upgrade().expect("ServerManager alive during tunnel spawn");
        Arc::new(ServerTunnelOrigin::new(mgr, shutdown_rx, shutting_down))
    }

    fn notify_remote_clients_shutdown(&self, reason: &str) -> usize {
        self.0
            .upgrade()
            .map(|mgr| mgr.notify_remote_clients_shutdown(reason))
            .unwrap_or(0)
    }

    fn remote_client_count(&self) -> usize {
        self.0
            .upgrade()
            .map(|mgr| mgr.remote_client_count())
            .unwrap_or(0)
    }

    fn wait_remote_clients_drain(
        &self,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let weak = Weak::clone(&self.0);
        Box::pin(async move {
            if let Some(mgr) = weak.upgrade() {
                mgr.wait_remote_clients_drain(timeout).await;
            }
        })
    }

    fn kick_remote_clients(&self) -> usize {
        self.0
            .upgrade()
            .map(|mgr| mgr.kick_remote_clients(None))
            .unwrap_or(0)
    }

    fn broadcast_remote_tunnel_status(&self, state: &RemoteTunnelState, logs: &[TunnelLogEntry]) {
        if let Some(mgr) = self.0.upgrade() {
            mgr.broadcast_remote_tunnel_status(state, logs);
        }
    }
}

/// Central daemon coordinator managing all `TabSession`s, `WorkspaceStore`,
/// client connections, resize arbitration, side-effect routing, idle compression,
/// config hot-reload, and **Remote Access** delegation.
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
    shell_history: ShellHistorySync,
    tabs: Mutex<HashMap<TabId, Arc<TabSession>>>,
    tab_consumers: Mutex<HashMap<TabId, tokio::task::AbortHandle>>,
    tab_status_watchdogs: Mutex<HashMap<TabId, StatusWatchdogEntry>>,
    next_watchdog_gen: AtomicU64,
    clients: ClientHub,
    remote_access: RemoteAccessCoordinator,
    config_watcher: Mutex<Option<ConfigWatcherHandle>>,
    shutdown_flag: AtomicBool,
    shutdown_notify: Arc<Notify>,
}


impl ServerManager {
    pub fn new(opts: ServerOpts) -> Result<Arc<Self>, ServerError> {
        let tunnel_spawner = default_tunnel_spawner();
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

            let remote_access = RemoteAccessCoordinator::new(
                Arc::clone(&auth_guard),
                RemoteAccessOptions {
                    enable_remote_http: opts.enable_remote_http,
                    enable_tunnel: opts.enable_cloudflare_tunnel,
                    shutdown_drain_timeout: REMOTE_SHUTDOWN_DRAIN_TIMEOUT,
                    announcement_config: Default::default(),
                    initial_password: cfg.remote.password.clone(),
                },
                RemoteAccessPorts {
                    host: Arc::new(ManagerRemoteHost(Weak::clone(weak))),
                    tunnel_spawner,
                    announcement_channels: AnnouncementChannels::default(),
                },
            );

            let shell_history = ShellHistorySync::new(
                opts.history_dir.clone(),
                opts.user_history_sync,
                opts.user_history_override.clone(),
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
                shell_history,
                tabs: Mutex::new(HashMap::new()),
                tab_consumers: Mutex::new(HashMap::new()),
                tab_status_watchdogs: Mutex::new(HashMap::new()),
                next_watchdog_gen: AtomicU64::new(0),
                clients: ClientHub::new(),
                remote_access,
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

    /// Returns the single-owner [`RemoteAccessCoordinator`] actor handle.
    pub fn remote_access(&self) -> &RemoteAccessCoordinator {
        &self.remote_access
    }

    /// Starts configured remote services by reconciling against the local `[remote]` config.
    pub async fn start_remote_services(self: &Arc<Self>) {
        if self.is_shutting_down() {
            return;
        }
        let cfg = self.config();
        if !cfg.remote.enabled {
            return;
        }
        if let Ok(outcome) = self
            .remote_access
            .reconcile(RemoteAccessSpec {
                enabled: cfg.remote.enabled,
                port: cfg.remote.port,
                password: cfg.remote.password,
            })
            .await
            && outcome.password_auto_populated
            && let Some(pw) = outcome.effective_password
        {
            self.config
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remote
                .password = pw;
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
            self.shell_history.reanchor(&live_tab_ids);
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

        self.remote_access.abort_immediately();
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

    /// Graceful async shutdown that delegates remote drain/HTTP/Tunnel teardown to
    /// [`RemoteAccessCoordinator`].
    pub async fn shutdown_async(&self) {
        self.shutdown();
        self.remote_access.shutdown().await;
    }

    /// Builds a `ServerControl::ServerStatusReport` tailored to `is_local`:
    /// - Local clients receive `remote_listen_addr`, live-RTT `remote_tunnel`, and `remote_tunnel_logs`
    ///   from a single tear-free coordinator snapshot.
    /// - Remote clients (`!is_local`) receive scrubbed zero-leak fields (`remote_listen_addr: None`,
    ///   `remote_tunnel: RemoteTunnelState::Disabled`, `remote_tunnel_logs: []`).
    pub fn status_report_for_client(&self, is_local: bool) -> ServerControl {
        let status = self.status_snapshot();
        if is_local {
            let snap = self.remote_access.snapshot();
            ServerControl::ServerStatusReport {
                pid: status.pid,
                version: status.version,
                vt_build_id: status.vt_build_id,
                workspace_count: status.workspace_count,
                tab_count: status.tab_count,
                local_clients: status.local_clients,
                remote_clients: status.remote_clients,
                remote_enabled: status.remote_enabled,
                remote_listen_addr: snap.listen_addr,
                conpty_fallback: status.conpty_fallback,
                uptime_secs: status.uptime_secs,
                remote_tunnel: snap.state,
                remote_tunnel_logs: snap.logs,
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
        let (local_clients, remote_clients) = self.clients.hello_counts();
        let conpty_fallback = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|t| t.is_conpty_fallback());
        let remote_enabled = self.config().remote.enabled;
        let remote_listen_addr = self.remote_access.snapshot().listen_addr;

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


    /// Appends any new post-watermark raw bytes from `tab_id`'s `shell_history` to the host
    /// user's resolved shell history file (or `user_history_override`) and atomically advances
    /// `<tab_dir>/.history_watermark` so repeated flushes are strictly idempotent.
    pub fn flush_tab_shell_history_to_user(&self, tab_id: &str, shell_override: Option<&str>) {
        self.shell_history
            .flush_tab(tab_id, shell_override, self.config().shell.as_deref());
    }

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
