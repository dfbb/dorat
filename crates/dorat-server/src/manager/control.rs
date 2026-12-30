use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dorat_core::attachment::MAX_ATTACHMENT_BYTES;
use dorat_core::config::{Config, effective_scrollback_max_bytes};
use dorat_core::grid::{MIN_COLS, MIN_ROWS};
use dorat_core::icons::{
    DEFAULT_WORKSPACE_ICON_ID, normalize_workspace_icon_id, pick_random_workspace_icon_id,
};
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, RemoteHostConfig, RemoteTunnelState,
    ResizeReason, ServerControl, TabGridSize, TunnelLogEntry, WireFrame, read_ipc_frame,
    write_ipc_frame,
};
use dorat_core::workspace::{StoreError, TabId};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::ServerError;
use crate::client_hub::ClientAuthCeiling;
use crate::client_outbound::{ClientOutbound, ClientSender, CloseMode};
use crate::session::{CONTINUATION_MAX_BYTES, TabSession};

use super::sessions::{dormant_wake_prefix, sanitize_custom_title, sanitize_initial_command};
use super::{
    DEFAULT_CELL_H_PX, DEFAULT_CELL_W_PX, DEFAULT_WORKSPACE_COLOR, REMOTE_SHUTDOWN_DRAIN_POLL,
    ServerManager, resolve_default_home_cwd,
};

impl ServerManager {
    /// Registers a new client connection (`is_local` MUST come from the authenticated transport).
    pub fn register_client(
        &self,
        is_local: bool,
        session_token: Option<String>,
    ) -> (u64, ClientOutbound) {
        self.clients
            .register(ClientAuthCeiling::from_is_local(is_local), session_token)
    }

    /// Registers a WebSocket client connection with its transport-authenticated identity ceiling.
    pub(crate) fn register_ws_client(
        &self,
        auth_kind: ClientKind,
        session_token: Option<String>,
    ) -> (u64, ClientOutbound) {
        self.clients
            .register(ClientAuthCeiling::from_ws_auth_kind(auth_kind), session_token)
    }

    /// Registers a client connection with custom outbound queue limits (for backpressure testing).
    pub fn register_client_with_limits(
        &self,
        is_local: bool,
        session_token: Option<String>,
        max_frames: usize,
        max_bytes: usize,
    ) -> (u64, ClientOutbound) {
        self.clients.register_with_limits(
            ClientAuthCeiling::from_is_local(is_local),
            session_token,
            max_frames,
            max_bytes,
        )
    }

    /// Cleanly disconnects a client, removing subscriptions and updating `?1004` focus aggregation.
    pub fn disconnect_client(&self, client_id: u64) {
        if !self.clients.disconnect(client_id) {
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
            tab.detach_client(client_id);
            tab.set_client_focus(client_id, false);
            self.notify_tab_focus_changed(tab.id());
        }
    }

    /// Immediately disconnects remote clients matching `session_token` (or ALL remote clients
    /// when `session_token` is `None`). Used on `/_remote/logout`, password rotation, and remote disable.
    pub fn kick_remote_clients(&self, session_token: Option<&str>) -> usize {
        let kicked_ids = self.clients.remote_matching_ids(session_token);
        let count = kicked_ids.len();
        for cid in kicked_ids {
            self.disconnect_client(cid);
        }
        count
    }

    /// Returns whether `client_id` negotiated `supports_compression` during `Hello`.
    pub fn client_supports_compression(&self, client_id: u64) -> bool {
        self.clients.supports_compression(client_id)
    }

    /// Returns the count of ALL currently registered remote (`!is_local`) client connections,
    /// regardless of whether `Hello` has completed.
    pub fn remote_client_count(&self) -> usize {
        self.clients.remote_client_count()
    }

    /// Closes a client's outbound queue without removing its record from the client hub.
    /// Preserves any already-queued graceful `closing_frame` so WS writer tasks finish
    /// flushing before unregistering via [`Self::disconnect_client`].
    pub fn close_client_outbound(&self, client_id: u64) {
        self.clients.close_outbound(client_id);
    }

    /// Broadcasts `ServerControl::ServerShuttingDown { reason }` to all currently registered
    /// remote clients (`!is_local`) and closes their outbound queues with graceful-shutdown
    /// status WITHOUT removing them from the client hub so [`Self::wait_remote_clients_drain`]
    /// waits for actual WebSocket flush completion.
    pub fn notify_remote_clients_shutdown(&self, reason: &str) -> usize {
        self.clients.notify_remote_shutdown(reason)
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
        self.clients.is_closed(client_id)
    }

    fn is_client_hello_done(&self, client_id: u64) -> bool {
        self.clients.is_hello_done(client_id)
    }

    fn is_client_local(&self, client_id: u64) -> bool {
        self.clients.is_local(client_id)
    }

    pub(super) fn is_client_desktop(&self, client_id: u64) -> bool {
        self.clients.is_desktop(client_id)
    }

    pub(super) fn current_remote_host_config(&self, cfg: &Config) -> RemoteHostConfig {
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
                let candidate_source_id = source_tab_id
                    .or_else(|| self.clients.viewed_tab_id(client_id));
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
                            let displaced_clients = self
                                .clients
                                .displace_moved_tab_viewers(&tab_id, &target_workspace_id);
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
            ClientControl::ClearScrollback { tab_id } => {
                self.handle_terminal_control_bytes(client_id, &tab_id, b"\x1b[3J");
            }
            ClientControl::SoftResetTerminal { tab_id } => {
                self.handle_terminal_control_bytes(client_id, &tab_id, b"\x1b[!p");
            }
            ClientControl::ResetTerminal { tab_id } => {
                // Abort any incomplete escape/CSI/OSC sequence (CAN 0x18), then emit RIS (`\x1bc`).
                self.handle_terminal_control_bytes(client_id, &tab_id, b"\x18\x1bc");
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
                if let Ok(frame) = WireFrame::server_control(&err) {
                    sender.close(CloseMode::WithFrame(frame));
                } else {
                    sender.close(CloseMode::Immediate);
                }
            }
            return;
        }

        let Some(outcome) = self.clients.complete_hello(
            client_id,
            requested_kind,
            vt_build_id,
            supports_snapshot,
            supports_compression,
        ) else {
            return;
        };
        let is_local = outcome.is_local;
        let is_desktop = outcome.effective_kind.is_desktop();
        let sender = outcome.sender;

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
        if is_desktop && self.is_history_encryption_paused() {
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

        let Some(meta) = self.clients.record_attach(
            client_id,
            tab_id,
            ws_id,
            prefer_snapshot,
            dorat_vt::vt_build_id(),
        ) else {
            return;
        };
        let sender = meta.sender;
        let client_kind = meta.kind;
        let use_snapshot = meta.use_snapshot;
        let prev_tab = meta.prev_tab;
        let old_tab_if_focused = meta.old_focused_tab;
        let is_focused = meta.is_focused;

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
        self.clients.record_detach(client_id, tab_id);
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

        let Some((client_kind, has_focused_desktop_on_tab)) =
            self.clients.resize_arbitration(client_id, tab_id)
        else {
            return;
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

        let Some((prev_tab, cur_tab)) =
            self.clients
                .record_focus(client_id, tab_id, resolved_ws_id.clone(), focused)
        else {
            return;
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

    fn handle_request_new_local_window(&self, client_id: u64) {
        if !self.clients.is_local(client_id) {
            self.send_error_to(
                client_id,
                "forbidden",
                "RequestNewLocalWindow is only permitted from local IPC clients",
            );
            return;
        }

        // Find the most recently focused (or connected) live LocalDesktop GUI client other than caller.
        let target_sender = self.clients.pick_other_local_desktop_gui(client_id);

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
        self.shell_history.snapshot_cleared(&valid_tab_ids);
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
        let Some(sender) = self.clients.sender(client_id) else {
            return;
        };
        if !self.clients.is_local(client_id) {
            self.send_error_to(
                client_id,
                "forbidden",
                "ShutdownServer is only permitted from local IPC clients",
            );
            return;
        }

        let ack = ServerControl::Pong { nonce: 0 };
        if let Ok(frame) = WireFrame::server_control(&ack) {
            sender.close(CloseMode::WithFrame(frame));
        } else {
            sender.close(CloseMode::Immediate);
        }
        self.shutdown();
    }

    fn handle_terminal_control_bytes(
        self: &Arc<Self>,
        client_id: u64,
        tab_id: &str,
        bytes: &[u8],
    ) {
        let Some(tab) = self.tab_session(tab_id) else {
            self.send_error_to(client_id, "tab_not_found", format!("tab not found: {tab_id}"));
            return;
        };
        let events = tab.process_pty_output(bytes.to_vec());
        self.dispatch_terminal_events(tab_id, events);
    }

    pub(super) fn clear_clients_viewing_tab(&self, tab_id: &str) {
        self.clients.clear_viewing_tab(tab_id);
    }

    pub(super) fn clear_clients_viewing_workspace(&self, ws_id: &str, tab_ids: &[TabId]) {
        self.clients.clear_viewing_workspace(ws_id, tab_ids);
    }

    pub(super) fn client_sender(&self, client_id: u64) -> Option<ClientSender> {
        self.clients.sender(client_id)
    }

    pub(super) fn send_control_to(&self, client_id: u64, msg: &ServerControl) {
        self.clients.send_control_to(client_id, msg);
    }

    pub(super) fn send_error_to(&self, client_id: u64, code: &str, message: impl Into<String>) {
        self.send_control_to(
            client_id,
            &ServerControl::Error {
                code: code.to_string(),
                message: message.into(),
            },
        );
    }

    pub(super) fn send_state_snapshot_to(&self, client_id: u64) {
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

    pub(super) fn broadcast_control(&self, msg: &ServerControl) {
        self.clients.broadcast_all(msg);
    }

    pub(super) fn broadcast_remote_tunnel_status(&self, state: &RemoteTunnelState, logs: &[TunnelLogEntry]) {
        let msg = ServerControl::RemoteTunnelStatus {
            state: state.clone(),
            logs: logs.to_vec(),
        };
        self.clients.broadcast_local_only(&msg);
    }

    pub(super) fn broadcast_history_encryption_status(&self, paused: bool) {
        let msg = ServerControl::HistoryEncryptionStatus { paused };
        self.clients.broadcast_desktop_only(&msg);
    }

    pub(super) fn broadcast_state_snapshot(&self) {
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
