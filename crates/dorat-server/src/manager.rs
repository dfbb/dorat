use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dorat_core::config::{Config, RemoteConfig, default_config_path, load_config_lenient};
use dorat_core::grid::{MIN_COLS, MIN_ROWS};
use dorat_core::icons::{DEFAULT_WORKSPACE_ICON_ID, normalize_workspace_icon_id};
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ResizeReason, ServerControl, TabGridSize,
    WireFrame, read_ipc_frame, write_ipc_frame,
};
use dorat_core::security::{AuthGuard, TrustedProxy, parse_cidrs};
use dorat_core::theme::{resolve_theme_spec, resolve_theme_watch_targets};
use dorat_core::workspace::{
    TabId, TabMeta, Workspace, WorkspaceId, WorkspaceStore, parse_osc7_uri_to_local_path,
};
use dorat_pty::{PtyHandle, PtyOutputMsg, PtySize, PtySpawnOpts, spawn_pty};
use dorat_vt::{TerminalEvent, ThemeColors};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex as TokioMutex, Notify, mpsc};

use crate::ServerError;
use crate::http::{RemoteHttpHandle, spawn_remote_http};
use crate::session::{
    CONTINUATION_MAX_BYTES, ClientOutbound, ClientSender, IDLE_COMPRESS_AFTER,
    MAX_GLOBAL_SNAPSHOT_BYTES, SnapshotBudget, TabSession, create_client_outbound,
    create_client_outbound_with_limits, ghostty_theme_to_vt,
};

const DEFAULT_WORKSPACE_COLOR: &str = "#89b4fa";
const DEFAULT_CELL_W_PX: u32 = 8;
const DEFAULT_CELL_H_PX: u32 = 16;
const CONFIG_RELOAD_DEBOUNCE: Duration = Duration::from_millis(200);
const PTY_COALESCE_MAX_BYTES: usize = 64 * 1024;
const RESTART_DIVIDER: &[u8] = b"\r\n--- Process restarted ---\r\n";

/// Configuration options for starting `dorat server`.
#[derive(Debug, Clone)]
pub struct ServerOpts {
    pub config_path: PathBuf,
    pub state_dir: PathBuf,
    /// Install SIGINT/SIGTERM/Ctrl-C handlers in `run_server`. Disable in unit tests.
    pub install_signal_handlers: bool,
    /// Enable `notify` file watching on `config.toml` with 200ms debounce.
    pub watch_config: bool,
    /// Bind remote HTTP/WS listener when `remote.enabled == true`.
    pub enable_remote_http: bool,
}

impl Default for ServerOpts {
    fn default() -> Self {
        Self {
            config_path: default_config_path(),
            state_dir: dorat_core::state_dir(),
            install_signal_handlers: true,
            watch_config: true,
            enable_remote_http: true,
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

/// Central daemon coordinator managing all `TabSession`s, `WorkspaceStore`,
/// client connections, resize arbitration, side-effect routing, idle compression,
/// config hot-reload, and remote HTTP handle.
pub struct ServerManager {
    opts: ServerOpts,
    server_instance_id: String,
    started_at: Instant,
    local_hostname: Option<String>,
    config: Mutex<Config>,
    is_dark: AtomicBool,
    auth_guard: Arc<AuthGuard>,
    snapshot_budget: Arc<SnapshotBudget>,
    store: Mutex<WorkspaceStore>,
    tabs: Mutex<HashMap<TabId, Arc<TabSession>>>,
    tab_consumers: Mutex<HashMap<TabId, tokio::task::AbortHandle>>,
    clients: Mutex<HashMap<u64, ClientRecord>>,
    next_client_id: AtomicU64,
    focus_seq: AtomicU64,
    remote_http: TokioMutex<Option<RemoteHttpHandle>>,
    remote_listen_addr: Mutex<Option<String>>,
    config_watcher: Mutex<Option<ConfigWatcherHandle>>,
    shutdown_flag: AtomicBool,
    shutdown_notify: Arc<Notify>,
}

impl ServerManager {
    /// Creates and initializes a `ServerManager`, loading `config.toml` leniently
    /// and restoring persisted named workspaces from `state_dir/workspaces.json`.
    pub fn new(opts: ServerOpts) -> Result<Arc<Self>, ServerError> {
        std::fs::create_dir_all(&opts.state_dir)?;

        let (cfg, warnings) = load_config_lenient(&opts.config_path);
        for w in &warnings {
            tracing::warn!(key = %w.key, message = %w.message, "config warning");
        }

        let trusted_proxy =
            TrustedProxy::parse(&cfg.remote.trusted_proxy).unwrap_or(TrustedProxy::None);
        let trusted_cidrs = parse_cidrs(&cfg.remote.trusted_proxy_cidrs).unwrap_or_default();
        let auth_guard = Arc::new(AuthGuard::new(
            &cfg.remote.password,
            trusted_proxy,
            trusted_cidrs,
        ));

        let workspaces_path = opts.state_dir.join("workspaces.json");
        let store = match WorkspaceStore::load_named_workspaces(&workspaces_path) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    path = %workspaces_path.display(),
                    "failed to load workspaces.json; starting with empty workspace store"
                );
                WorkspaceStore::new_empty()
            }
        };

        let restored_tabs: Vec<TabMeta> = store.tabs();

        let mgr = Arc::new(Self {
            opts,
            server_instance_id: generate_server_instance_id(),
            started_at: Instant::now(),
            local_hostname: detect_local_hostname(),
            config: Mutex::new(cfg),
            is_dark: AtomicBool::new(true),
            auth_guard,
            snapshot_budget: SnapshotBudget::new(MAX_GLOBAL_SNAPSHOT_BYTES),
            store: Mutex::new(store),
            tabs: Mutex::new(HashMap::new()),
            tab_consumers: Mutex::new(HashMap::new()),
            clients: Mutex::new(HashMap::new()),
            next_client_id: AtomicU64::new(1),
            focus_seq: AtomicU64::new(1),
            remote_http: TokioMutex::new(None),
            remote_listen_addr: Mutex::new(None),
            config_watcher: Mutex::new(None),
            shutdown_flag: AtomicBool::new(false),
            shutdown_notify: Arc::new(Notify::new()),
        });

        // Restore saved tabs for persisted named workspaces (empty named workspaces stay at 0 tabs!).
        let default_size = TabGridSize {
            cols: MIN_COLS,
            rows: MIN_ROWS,
            cell_w_px: DEFAULT_CELL_W_PX,
            cell_h_px: DEFAULT_CELL_H_PX,
        };
        for tab_meta in restored_tabs {
            let cwd = tab_meta.cwd.as_deref().map(PathBuf::from);
            if let Err(e) = mgr.create_and_spawn_tab_session(&tab_meta.id, default_size, cwd) {
                tracing::warn!(
                    tab_id = %tab_meta.id,
                    error = %e,
                    "failed to restore tab PTY on server startup"
                );
            }
        }

        Ok(mgr)
    }

    /// Starts background daemon tasks: 30s idle scrollback compression, `notify` config watcher,
    /// and optional remote HTTP/WS listener.
    pub async fn start_background_services(self: &Arc<Self>) {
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

        // 3. Remote HTTP/WS server binding (if enabled in config).
        if self.opts.enable_remote_http {
            let remote_cfg = self.config().remote;
            if remote_cfg.enabled {
                self.rebind_remote_http(&remote_cfg).await;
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
    /// and rebinding `RemoteHttpHandle` when listener settings change.
    pub async fn reload_config(self: &Arc<Self>) {
        let (new_cfg, warnings) = load_config_lenient(&self.opts.config_path);
        let has_fatal_parse_error = warnings
            .iter()
            .any(|w| w.key == "<syntax>" || w.key == "<file>");
        for w in &warnings {
            tracing::warn!(key = %w.key, message = %w.message, "config reload warning");
        }
        if has_fatal_parse_error {
            tracing::warn!("skipping hot-reload while config.toml has syntax/read errors");
            return;
        }

        let old_cfg = {
            let mut guard = self.config.lock().unwrap_or_else(|e| e.into_inner());
            let prev = guard.clone();
            *guard = new_cfg.clone();
            prev
        };

        // 1. Update theme colors and scrollback limit on all authoritative terminals.
        let vt_theme = self.resolve_vt_theme(&new_cfg);
        let tabs: Vec<Arc<TabSession>> = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for tab in tabs {
            if let Err(e) = tab.apply_config_update(&vt_theme, new_cfg.scrollback_max_bytes) {
                tracing::debug!(tab_id = %tab.id(), error = %e, "failed to apply theme update to tab");
            }
        }

        // 2. Update proxy policy on AuthGuard.
        let trusted_proxy =
            TrustedProxy::parse(&new_cfg.remote.trusted_proxy).unwrap_or(TrustedProxy::None);
        let trusted_cidrs = parse_cidrs(&new_cfg.remote.trusted_proxy_cidrs).unwrap_or_default();
        self.auth_guard
            .update_proxy_policy(trusted_proxy, trusted_cidrs);

        // 3. Rotate password / revoke sessions & kick active remote clients if password changed or remote disabled.
        let password_changed = new_cfg.remote.password != old_cfg.remote.password;
        let remote_disabled = old_cfg.remote.enabled && !new_cfg.remote.enabled;
        if password_changed || remote_disabled {
            self.auth_guard.update_password(&new_cfg.remote.password);
            let kicked = self.kick_remote_clients(None);
            tracing::info!(
                kicked,
                password_changed,
                remote_disabled,
                "updated remote auth policy and disconnected remote clients"
            );
        }

        // 4. Rebind remote HTTP/WS listener when bind address, port, enabled flag, or TLS policy changes.
        let listener_changed = new_cfg.remote.enabled != old_cfg.remote.enabled
            || new_cfg.remote.bind_addr != old_cfg.remote.bind_addr
            || new_cfg.remote.port != old_cfg.remote.port
            || new_cfg.remote.allow_insecure_http != old_cfg.remote.allow_insecure_http;
        if self.opts.enable_remote_http && listener_changed {
            self.rebind_remote_http(&new_cfg.remote).await;
        }

        // 5. Keep external theme directory/file watches synchronized with the latest config.
        self.sync_config_watches(&new_cfg, false);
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

    pub fn workspaces_path(&self) -> PathBuf {
        self.opts.state_dir.join("workspaces.json")
    }

    pub fn tab_session(&self, tab_id: &str) -> Option<Arc<TabSession>> {
        self.tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(tab_id)
            .cloned()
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

    /// Triggers graceful daemon shutdown: persists named workspaces, signals listeners
    /// and background loops, stops config watcher, and kills all live PTYs.
    pub fn shutdown(&self) {
        if self.shutdown_flag.swap(true, Ordering::AcqRel) {
            return;
        }
        self.persist_named_workspaces();
        *self
            .config_watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        // Abort all PTY consumer tasks and tear down live PTYs off-lock.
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

    /// Graceful async shutdown that also drops any bound `RemoteHttpHandle`.
    pub async fn shutdown_async(&self) {
        self.shutdown();
        let mut guard = self.remote_http.lock().await;
        if let Some(handle) = guard.take() {
            handle.mark_shutting_down();
            handle.shutdown();
        }
        *self
            .remote_listen_addr
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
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
            version: env!("CARGO_PKG_VERSION").to_string(),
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

    /// Returns current workspaces, ordered tabs, and per-tab grid sizes.
    pub fn workspaces_snapshot(
        &self,
    ) -> (Vec<Workspace>, Vec<TabMeta>, BTreeMap<TabId, TabGridSize>) {
        let (workspaces, tabs) = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            (store.workspaces().to_vec(), store.tabs())
        };
        let tab_sizes = {
            let map = self.tabs.lock().unwrap_or_else(|e| e.into_inner());
            map.iter()
                .map(|(id, sess)| (id.clone(), sess.size()))
                .collect()
        };
        (workspaces, tabs, tab_sizes)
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
                    tab.enqueue_pty_write(data.to_vec());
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
                    "client may only send ControlJson or PtyInput frames",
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
            } => {
                self.handle_hello(
                    client_id,
                    protocol_version,
                    client_kind,
                    vt_build_id,
                    supports_snapshot,
                    dark,
                );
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
            } => {
                let color = if color.trim().is_empty() {
                    DEFAULT_WORKSPACE_COLOR.to_string()
                } else {
                    color
                };
                let icon = normalize_workspace_icon_id(&icon).to_string();
                let (_, tab_id) = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    let (ws_id, tab_id) = store.create_workspace(name, color, icon);
                    if let Some(ref c) = cwd {
                        let _ = store.set_tab_cwd(&tab_id, Some(c.clone()));
                    }
                    (ws_id, tab_id)
                };
                let size = TabGridSize {
                    cols: cols.unwrap_or(MIN_COLS).max(MIN_COLS),
                    rows: rows.unwrap_or(MIN_ROWS).max(MIN_ROWS),
                    cell_w_px: cell_w_px.unwrap_or(DEFAULT_CELL_W_PX).max(1),
                    cell_h_px: cell_h_px.unwrap_or(DEFAULT_CELL_H_PX).max(1),
                };
                if let Err(e) =
                    self.create_and_spawn_tab_session(&tab_id, size, cwd.map(PathBuf::from))
                {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = store.close_tab(&tab_id);
                    self.send_error_to(client_id, "spawn_failed", e.to_string());
                    return Ok(());
                }
                self.persist_named_workspaces();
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
                        self.persist_named_workspaces();
                        self.broadcast_state_snapshot();
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::DeleteWorkspace { workspace_id } => {
                let removed_tabs = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.delete_workspace(&workspace_id)
                };
                match removed_tabs {
                    Ok(tab_ids) => {
                        for tid in &tab_ids {
                            self.teardown_tab_session(tid);
                        }
                        self.clear_clients_viewing_workspace(&workspace_id, &tab_ids);
                        self.persist_named_workspaces();
                        self.broadcast_state_snapshot();
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::CreateTab {
                workspace_id,
                cwd,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
            } => {
                let tab_id = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.create_tab(&workspace_id, cwd.clone())
                };
                match tab_id {
                    Ok(tab_id) => {
                        let size = TabGridSize {
                            cols: cols.unwrap_or(MIN_COLS).max(MIN_COLS),
                            rows: rows.unwrap_or(MIN_ROWS).max(MIN_ROWS),
                            cell_w_px: cell_w_px.unwrap_or(DEFAULT_CELL_W_PX).max(1),
                            cell_h_px: cell_h_px.unwrap_or(DEFAULT_CELL_H_PX).max(1),
                        };
                        if let Err(e) = self.create_and_spawn_tab_session(
                            &tab_id,
                            size,
                            cwd.map(PathBuf::from),
                        ) {
                            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                            let _ = store.close_tab(&tab_id);
                            self.send_error_to(client_id, "spawn_failed", e.to_string());
                            return Ok(());
                        }
                        self.persist_named_workspaces();
                        self.broadcast_state_snapshot();
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::CloseTab { tab_id } => {
                let res = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.close_tab(&tab_id)
                };
                match res {
                    Ok(_outcome) => {
                        self.teardown_tab_session(&tab_id);
                        self.clear_clients_viewing_tab(&tab_id);
                        self.persist_named_workspaces();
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
                        self.persist_named_workspaces();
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
                        self.persist_named_workspaces();
                        self.broadcast_state_snapshot();
                    }
                    Err(e) => self.send_error_to(client_id, "store_error", e.to_string()),
                }
            }
            ClientControl::RestartTab { tab_id } => {
                self.handle_restart_tab(client_id, &tab_id);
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
                let report = self.status_snapshot().into_control_report();
                self.send_control_to(client_id, &report);
            }
            ClientControl::RequestNewLocalWindow => {
                self.handle_request_new_local_window(client_id);
            }
            ClientControl::Ping { nonce } => {
                self.send_control_to(client_id, &ServerControl::Pong { nonce });
            }
            ClientControl::ShutdownServer => {
                self.handle_shutdown_server(client_id);
            }
        }
        Ok(())
    }

    fn handle_hello(
        self: &Arc<Self>,
        client_id: u64,
        protocol_version: u32,
        requested_kind: ClientKind,
        vt_build_id: Option<String>,
        supports_snapshot: bool,
        dark: Option<bool>,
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

        let (is_local, effective_kind, sender) = {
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
            (rec.is_local, effective_kind, rec.sender.clone())
        };

        // Apply host appearance preference only from local desktop clients (4A).
        if is_local
            && let Some(d) = dark
        {
            self.apply_host_appearance(d);
        }

        // Auto-create 1 unnamed workspace + 1 tab when a local desktop connects and global store is empty.
        let mut created_initial = false;
        if is_local && effective_kind == ClientKind::LocalDesktop {
            let need_initial = self
                .store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .workspaces()
                .is_empty();
            if need_initial {
                let (_, tab_id) = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.create_workspace(
                        None,
                        DEFAULT_WORKSPACE_COLOR.to_string(),
                        DEFAULT_WORKSPACE_ICON_ID.to_string(),
                    )
                };
                let default_size = TabGridSize {
                    cols: MIN_COLS,
                    rows: MIN_ROWS,
                    cell_w_px: DEFAULT_CELL_W_PX,
                    cell_h_px: DEFAULT_CELL_H_PX,
                };
                if let Err(e) = self.create_and_spawn_tab_session(&tab_id, default_size, None) {
                    tracing::error!(tab_id = %tab_id, error = %e, "failed to spawn initial local tab");
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = store.close_tab(&tab_id);
                } else {
                    created_initial = true;
                }
            }
        }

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
            server_version: env!("CARGO_PKG_VERSION").to_string(),
            server_pid: std::process::id(),
            server_instance_id: self.server_instance_id.clone(),
            resize_pull_scrollback: !cfg!(target_os = "windows"),
            scrollback_max_bytes: cfg.scrollback_max_bytes,
            continuation_max_bytes: CONTINUATION_MAX_BYTES,
            is_local,
            conpty_fallback,
            client_id,
        };
        sender.enqueue_control(&welcome);

        if created_initial {
            self.broadcast_state_snapshot();
        } else {
            self.send_state_snapshot_to(client_id);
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

        let (sender, client_kind, use_snapshot, old_tab_if_focused, is_focused) = {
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
                prev_tab
            } else {
                None
            };
            (
                rec.sender.clone(),
                rec.kind,
                use_snap,
                old_focused,
                rec.focused,
            )
        };

        // Update ?1004 focus aggregation when a focused client switches attached tab.
        if let Some(old_tid) = old_tab_if_focused
            && let Some(old_tab) = self.tab_session(&old_tid)
        {
            old_tab.set_client_focus(client_id, false);
        }
        if is_focused {
            tab.set_client_focus(client_id, true);
            self.clear_tab_attention_if_set(tab_id);
        }

        // Attach and synchronize the client FIRST so catch-up / initial sync frames always
        // precede any attach-triggered `PtyResizeEvent` and `TabResized`.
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

        // Apply optional attach-time resize subject to authorization & Decision 3 arbitration
        // strictly AFTER attach_client has queued catch-up / Ready / FormatterSync.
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
    }

    fn handle_detach_tab(&self, client_id: u64, tab_id: &str) {
        if let Some(tab) = self.tab_session(tab_id) {
            tab.detach_client(client_id);
            tab.set_client_focus(client_id, false);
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
                rec.viewed_workspace_id = resolved_ws_id;
            }
            rec.focused = focused;
            if focused {
                rec.last_focus_seq = self.focus_seq.fetch_add(1, Ordering::Relaxed);
            }
            (prev, rec.viewed_tab_id.clone())
        };

        // If client switched tabs, clear its focus on the previous tab first.
        if prev_tab != cur_tab
            && let Some(old_tid) = prev_tab
            && let Some(old_tab) = self.tab_session(&old_tid)
        {
            old_tab.set_client_focus(client_id, false);
        }

        if let Some(tid) = cur_tab {
            if let Some(tab) = self.tab_session(&tid) {
                tab.set_client_focus(client_id, focused);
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
        let vt_theme = self.resolve_vt_theme(&cfg);
        let tabs: Vec<Arc<TabSession>> = self
            .tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for tab in tabs {
            let _ = tab.apply_config_update(&vt_theme, cfg.scrollback_max_bytes);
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

        // Bump generation and abort any old PTY consumer BEFORE writing divider / spawning new PTY.
        let new_gen = tab.next_pty_gen();
        if let Some(old_consumer) = self
            .tab_consumers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id)
        {
            old_consumer.abort();
        }
        if let Some(old_pty) = tab.replace_pty(None) {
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
        let events = tab.process_pty_output(bytes);
        self.dispatch_terminal_events(tab_id, events);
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
        let new_gen = tab.next_pty_gen();
        if let Some(old_consumer) = self
            .tab_consumers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id)
        {
            old_consumer.abort();
        }
        if let Some(old_pty) = tab.replace_pty(None) {
            teardown_ptys_async(vec![old_pty]);
        }
        self.spawn_pty_for_tab(&tab, new_gen, shell, args, cwd)
    }

    fn create_and_spawn_tab_session(
        self: &Arc<Self>,
        tab_id: &str,
        size: TabGridSize,
        cwd: Option<PathBuf>,
    ) -> Result<Arc<TabSession>, ServerError> {
        let cfg = self.config();
        let vt_theme = self.resolve_vt_theme(&cfg);
        let tab = TabSession::new(tab_id.to_string(), size, cfg.scrollback_max_bytes, &vt_theme)?;
        let pty_gen = tab.next_pty_gen();
        self.tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tab_id.to_string(), Arc::clone(&tab));

        if let Err(e) = self.spawn_pty_for_tab(&tab, pty_gen, cfg.shell, Vec::new(), cwd) {
            self.tabs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(tab_id);
            return Err(ServerError::Io(e));
        }
        Ok(tab)
    }

    fn spawn_pty_for_tab(
        self: &Arc<Self>,
        tab: &Arc<TabSession>,
        pty_gen: u64,
        shell: Option<String>,
        args: Vec<String>,
        cwd: Option<PathBuf>,
    ) -> io::Result<()> {
        let size = tab.size();
        let (out_tx, mut out_rx) = mpsc::channel::<PtyOutputMsg>(256);

        let spawn_opts = PtySpawnOpts {
            shell,
            args,
            cwd,
            env: Vec::new(),
            size: PtySize {
                cols: size.cols,
                rows: size.rows,
                cell_w_px: size.cell_w_px,
                cell_h_px: size.cell_h_px,
            },
        };

        let pty = Arc::new(spawn_pty(spawn_opts, move |msg| {
            let _ = out_tx.blocking_send(msg);
        })?);

        if let Some(old) = tab.replace_pty(Some(pty)) {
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
                            let events = tab_ref.process_pty_output(bytes);
                            mgr_ref.dispatch_terminal_events(&tab_id, events);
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
                                let events = tab_ref.process_pty_output(bytes);
                                mgr_ref.dispatch_terminal_events(&tab_id, events);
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
                self.teardown_tab_session(tab_id);
                self.clear_clients_viewing_tab(tab_id);
                self.persist_named_workspaces();
                self.broadcast_control(&ServerControl::TabExited {
                    tab_id: tab_id.to_string(),
                    code: status.code,
                    signal: status.signal,
                    auto_closed: true,
                });
                self.broadcast_state_snapshot();
            }
            Ok(None) => {
                // Abnormal exit (non-zero or signaled): keep tab with exit banner + Restart button.
                if let Some(tab) = self.tab_session(tab_id)
                    && let Some(old_pty) = tab.replace_pty(None)
                {
                    teardown_ptys_async(vec![old_pty]);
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
        if events.is_empty() {
            return;
        }
        let mut state_dirty = false;
        let mut persist_needed = false;

        for ev in events {
            match ev {
                TerminalEvent::WritePty(_) | TerminalEvent::RenderHold(_) => {}
                TerminalEvent::TitleChanged(title) => {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    if store.set_tab_title(tab_id, title).is_ok() {
                        state_dirty = true;
                    }
                }
                TerminalEvent::PwdChanged(raw_uri) => {
                    if let Some(path) =
                        parse_osc7_uri_to_local_path(&raw_uri, self.local_hostname.as_deref())
                    {
                        let cwd_str = path.to_string_lossy().into_owned();
                        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                        if store.set_tab_cwd(tab_id, Some(cwd_str)).is_ok() {
                            state_dirty = true;
                            if let Some(tab) = store.tab(tab_id)
                                && store
                                    .workspace(&tab.workspace_id)
                                    .is_some_and(Workspace::is_named)
                            {
                                persist_needed = true;
                            }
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
                    let title = {
                        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = store.set_tab_attention(tab_id, true);
                        store
                            .tab(tab_id)
                            .map(|t| t.display_title().to_string())
                            .unwrap_or_else(|| "Terminal".to_string())
                    };
                    self.broadcast_control(&ServerControl::TabAttention {
                        tab_id: tab_id.to_string(),
                        attention: true,
                    });
                    if let Some(target) = self.pick_single_notification_target() {
                        target.enqueue_control(&ServerControl::DesktopNotification {
                            tab_id: tab_id.to_string(),
                            title,
                            body: "Terminal bell".to_string(),
                        });
                    }
                }
                TerminalEvent::DesktopNotification { title, body } => {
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
                            tab_id: tab_id.to_string(),
                            title,
                            body,
                        });
                    }
                }
            }
        }

        if persist_needed {
            self.persist_named_workspaces();
        }
        if state_dirty {
            self.broadcast_state_snapshot();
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

    fn persist_named_workspaces(&self) {
        let path = self.workspaces_path();
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = store.save_named_workspaces(&path) {
            tracing::warn!(error = %e, path = %path.display(), "failed to persist named workspaces");
        }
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
        self.send_control_to(
            client_id,
            &ServerControl::StateSnapshot {
                workspaces,
                tabs,
                tab_sizes,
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

    fn broadcast_state_snapshot(&self) {
        let (workspaces, tabs, tab_sizes) = self.workspaces_snapshot();
        self.broadcast_control(&ServerControl::StateSnapshot {
            workspaces,
            tabs,
            tab_sizes,
        });
    }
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
            let _ = pty.kill();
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
