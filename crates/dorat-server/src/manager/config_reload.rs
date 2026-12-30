use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use dorat_core::config::{
    Config, effective_scrollback_max_bytes, load_config_lenient, update_config_in_place_batch,
};
use dorat_core::protocol::{RemoteHostConfigPatch, ServerControl, ValidatedHostConfigPatch};
use dorat_core::theme::{WebThemePayload, resolve_theme_spec, resolve_theme_watch_targets};
use dorat_core::workspace::TabId;
use dorat_vt::ThemeColors;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

use crate::ServerError;
use crate::remote_access::{RemoteAccessError, RemoteAccessSpec, RetryOutcome};
use crate::session::{TabSession, ghostty_theme_to_vt};

use super::{CONFIG_RELOAD_DEBOUNCE, ServerManager, resolve_history_write_mode};

#[derive(Default)]
pub(super) struct WatchFilterState {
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

pub(super) struct ConfigWatcherHandle {
    watcher: RecommendedWatcher,
    watched_paths: HashSet<PathBuf>,
    filter: Arc<Mutex<WatchFilterState>>,
}


impl ServerManager {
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
                        // Re-attach direct file watches (config.toml + external theme files)
                        // BEFORE reading disk: if an editor atomically replaced a file with a
                        // new inode, re-watching first ensures reload_config() reads the latest
                        // file even if another rename lands during unwatch->watch, and leaves
                        // no post-reload unwatch gap when a subsequent atomic rename runs
                        // immediately after reload side effects (e.g. client kick).
                        let active_cfg = mgr.config();
                        mgr.sync_config_watches(&active_cfg, true);
                        mgr.reload_config().await;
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
        // broadcasting post-rotation control frames, reconcile Remote Access through
        // the single-owner actor. On fail-closed error, leave `self.config` untouched.
        match self
            .remote_access
            .reconcile(RemoteAccessSpec {
                enabled: new_cfg.remote.enabled,
                port: new_cfg.remote.port,
                password: new_cfg.remote.password.clone(),
            })
            .await
        {
            Ok(outcome) => {
                if let Some(pw) = outcome.effective_password {
                    new_cfg.remote.password = pw;
                }
            }
            Err(RemoteAccessError::FailClosed(_) | RemoteAccessError::ShuttingDown) => {
                return;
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

        // 2. Broadcast web theme & host-authoritative config changes after auth/session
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

    /// Triggers an immediate retry on the active **Tunnel** supervisor, or attempts fresh
    /// remote startup/reload if the server previously failed closed.
    pub async fn trigger_remote_tunnel_retry(self: &Arc<Self>) {
        if self.is_shutting_down() {
            return;
        }
        if self.remote_access.retry_tunnel().await == RetryOutcome::WokeActiveTunnel {
            return;
        }
        if self.opts.config_path.exists() {
            self.reload_config().await;
        } else {
            self.start_remote_services().await;
        }
    }

    pub(super) fn handle_set_appearance(&self, client_id: u64, dark: bool) {
        if !self.clients.is_local(client_id) {
            return;
        }
        self.apply_host_appearance(dark);
    }

    pub(super) fn apply_host_appearance(&self, dark: bool) {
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

    pub(super) async fn handle_update_host_config(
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
        let validated: Vec<_> = match RemoteHostConfigPatch::validate_batch(patches) {
            Ok(items) => items
                .into_iter()
                .map(ValidatedHostConfigPatch::into_config_patch)
                .collect(),
            Err(err) => {
                self.send_error_to(client_id, "invalid_config", err.to_string());
                return;
            }
        };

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

    fn theme_extra_dirs(&self) -> Vec<PathBuf> {
        self.opts
            .config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| vec![p.join("themes")])
            .unwrap_or_default()
    }

    pub(super) fn resolve_vt_theme(&self, cfg: &Config) -> ThemeColors {
        let is_dark = self.is_dark.load(Ordering::Acquire);
        let extra_dirs = self.theme_extra_dirs();
        let theme = resolve_theme_spec(&cfg.theme, is_dark, &extra_dirs);
        ghostty_theme_to_vt(&theme)
    }

    pub(super) fn resolve_web_theme_with_mode(&self, cfg: &Config, is_dark: bool) -> WebThemePayload {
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

}
