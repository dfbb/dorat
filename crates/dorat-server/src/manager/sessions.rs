use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::attachment::{
    AttachmentError, MAX_ATTACHMENT_BYTES, ShellFlavor, ShellOs, detect_image_format,
    escape_path_for_flavor,
};
use dorat_core::config::{
    MAX_SSH_HOST_COMMAND_BYTES, MAX_SSH_HOST_TITLE_CHARS, effective_scrollback_max_bytes,
};
use dorat_core::history_format::is_safe_tab_id;
use dorat_core::protocol::{ServerControl, TabGridSize};
use dorat_core::workspace::{TabId, cwd_display_leaf};
use dorat_pty::{PtyOutputMsg, PtySize, PtySpawnOpts, spawn_pty};
use tokio::sync::mpsc;

use crate::ServerError;
use crate::session::TabSession;

use super::{
    ATTACHMENT_SEMAPHORE_TIMEOUT, CWD_SAMPLE_MIN_INTERVAL, PTY_COALESCE_MAX_BYTES,
    RESTART_DIVIDER, ServerManager, teardown_ptys_async,
};

impl ServerManager {
    /// Resolves the concrete [`ShellFlavor`] running in `tab_id` (P2-6 & P2-7).
    pub(super) fn shell_flavor_for_tab(&self, tab_id: &str) -> ShellFlavor {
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

    pub(super) fn handle_restart_tab(self: &Arc<Self>, client_id: u64, tab_id: &str) {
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

    pub(super) fn create_and_spawn_tab_session(
        self: &Arc<Self>,
        tab_id: &str,
        size: TabGridSize,
        cwd: Option<PathBuf>,
        source_tab_id: Option<&str>,
    ) -> Result<Arc<TabSession>, ServerError> {
        self.create_and_spawn_tab_session_with_initial_command(tab_id, size, cwd, source_tab_id, None)
    }

    pub(super) fn create_and_spawn_tab_session_with_initial_command(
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

    pub(super) fn try_flush_pending_initial_command(&self, tab: &TabSession, expected_gen: u64) -> bool {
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

    pub(super) async fn handle_attachment_upload(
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

    pub(super) fn spawn_pty_for_tab(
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
                    let hist_path = self.shell_history.prepare_for_spawn(
                        &tab_id_str,
                        &tab_dir,
                        shell.as_deref(),
                        cfg.shell.as_deref(),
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

    pub(super) fn teardown_tab_session(&self, tab_id: &str) {
        self.abort_tab_status_watchdog(tab_id);
        self.notification_router
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_tab_removed(tab_id);
        self.shell_history.forget_tab(tab_id);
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

    /// Samples foreground process CWD from a live PTY (macOS `proc_pidinfo`) off-lock and
    /// updates `WorkspaceStore` ONLY when the OS CWD actually changed since baseline or no
    /// CWD (e.g. OSC 7) has been recorded yet — preventing unchanged local shell CWD from
    /// clobbering OSC 7 updates and never emitting unsolicited `StateSnapshot` frames on attach.
    pub(super) fn sample_tab_foreground_cwd(&self, tab_id: &str, throttled: bool) -> bool {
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

}

pub(super) fn sanitize_custom_title(raw: Option<String>) -> Option<String> {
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

pub(super) fn sanitize_initial_command(raw: Option<String>) -> Option<String> {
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

