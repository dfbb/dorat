use std::time::{Duration, Instant};

use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::protocol::{
    ClientControl, PROTOCOL_VERSION, ServerControl, SnapshotPhase, TabGridSize, WireFrame,
};
use dorat_core::workspace::{TabAgentStatus, TabExitState, TabId, TaskState};
use dorat_vt::{SnapshotRestore, Terminal, TerminalConfig};

use super::replica::{ReplicaVt, TabReplica, sync_replica_cursor_and_overscan};
use super::{
    ClientViewError, DEFAULT_CONTINUATION_MAX_BYTES, SyncOutputHold, ViewEffects,
    WindowSessionView,
};
use crate::chrome::PopoverKind;
use crate::modals::{ActiveModal, ContextMenuKind, RemoteStopReason};
use crate::runtime::ClientAction;
use crate::transport::RemoteConnectStage;

impl WindowSessionView {
    pub(super) fn record_delivered_notification_slot(&mut self, tab_id: &str, slot_id: &str) {
        if slot_id.is_empty() {
            return;
        }
        let slots = self
            .delivered_notification_slots
            .entry(tab_id.to_string())
            .or_default();
        if !slots.iter().any(|s| s == slot_id) {
            slots.push(slot_id.to_string());
        }
    }

    pub(super) fn withdraw_tab_notification_slots(
        &mut self,
        tab_id: &str,
        actions: &mut Vec<ClientAction>,
    ) {
        if let Some(slots) = self.delivered_notification_slots.remove(tab_id)
            && !slots.is_empty()
        {
            actions.push(ClientAction::WithdrawNotifications(slots));
        }
    }

    pub(super) fn withdraw_tab_notification_slots_prefix(
        &mut self,
        tab_id: &str,
        prefix: &str,
        actions: &mut Vec<ClientAction>,
    ) {
        let mut withdrawn = Vec::new();
        if let Some(slots) = self.delivered_notification_slots.get_mut(tab_id) {
            let mut i = 0;
            while i < slots.len() {
                if slots[i].starts_with(prefix) {
                    withdrawn.push(slots.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            if slots.is_empty() {
                self.delivered_notification_slots.remove(tab_id);
            }
        }
        if !withdrawn.is_empty() {
            actions.push(ClientAction::WithdrawNotifications(withdrawn));
        }
    }

    pub(super) fn withdraw_all_notification_slots_prefix(
        &mut self,
        prefix: &str,
        actions: &mut Vec<ClientAction>,
    ) {
        let mut withdrawn = Vec::new();
        self.delivered_notification_slots.retain(|_, slots| {
            let mut i = 0;
            while i < slots.len() {
                if slots[i].starts_with(prefix) {
                    withdrawn.push(slots.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            !slots.is_empty()
        });
        if !withdrawn.is_empty() {
            actions.push(ClientAction::WithdrawNotifications(withdrawn));
        }
    }

    pub(super) fn withdraw_all_notification_slots(&mut self, actions: &mut Vec<ClientAction>) {
        let mut withdrawn = Vec::new();
        for (_, slots) in self.delivered_notification_slots.drain() {
            withdrawn.extend(slots);
        }
        if !withdrawn.is_empty() {
            actions.push(ClientAction::WithdrawNotifications(withdrawn));
        }
    }


    pub(super) fn is_tab_subscribed(&self, tab_id: &str) -> bool {
        self.viewed_tab_id.as_deref() == Some(tab_id)
            || self.background_lru.iter().any(|id| id == tab_id)
    }

    pub(super) fn handle_seq_gap(&mut self, tab_id: &str, effects: &mut ViewEffects) {
        self.replicas.remove(tab_id);
        self.remove_from_lru(tab_id);
        if self.attached_tab_id.as_deref() == Some(tab_id) {
            self.attached_tab_id = None;
        }
        if self.viewed_tab_id.as_deref() == Some(tab_id) {
            self.clear_active_url_hover_on_content_change(&mut effects.actions);
            self.sync_hold = SyncOutputHold::None;
            self.emit_attach_for_tab_with_snapshot(
                tab_id,
                None,
                self.prefer_snapshot(),
                &mut effects.outbound,
            );
            self.attached_tab_id = Some(tab_id.to_string());
            self.mark_dirty();
            effects.actions.push(ClientAction::Redraw);
        } else {
            effects.push_control(&ClientControl::DetachTab {
                tab_id: tab_id.to_string(),
            });
        }
    }

    /// Processes a single `WireFrame` received from `dorat server`.
    pub fn handle_server_frame(&mut self, frame: WireFrame) -> Result<ViewEffects, ClientViewError> {
        self.handle_server_frame_at(frame, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::handle_server_frame`] for local echo
    /// reconciliation and DEC Mode 2026 hold timing.
    pub fn handle_server_frame_at(
        &mut self,
        frame: WireFrame,
        now: Instant,
    ) -> Result<ViewEffects, ClientViewError> {
        let mut effects = ViewEffects::default();

        match frame {
            WireFrame::ControlJson(_) => {
                if let Some(ctrl) = frame.parse_server_control()? {
                    self.handle_server_control(ctrl, &mut effects)?;
                }
            }
            WireFrame::PtyOutput { tab_id, seq, data } => {
                let gap = self
                    .replicas
                    .get(&tab_id)
                    .is_some_and(|r| r.last_seq > 0 && seq > r.last_seq.saturating_add(1));
                if gap {
                    tracing::warn!(
                        tab_id = %tab_id,
                        seq,
                        "PtyOutput sequence gap detected; dropping replica and requesting resync"
                    );
                    self.handle_seq_gap(&tab_id, &mut effects);
                    return Ok(effects);
                }

                if let Some(replica) = self.replicas.get_mut(&tab_id) {
                    if seq <= replica.last_seq {
                        return Ok(effects);
                    }
                    let prev_alt = replica.vt.terminal().is_alt_screen();
                    replica.vt.terminal_mut().vt_write(&data);
                    replica.overlay.search.compiled_key = None;
                    replica.reconcile_selection_after_mutation(prev_alt);
                    let is_viewed = self.viewed_tab_id.as_deref() == Some(tab_id.as_str());
                    let _ = replica.sync_viewport_scroll_from_vt();
                    replica.last_seq = seq;
                    replica.viewport_gen = replica.viewport_gen.saturating_add(1);
                    replica.render_dirty = true;
                    if is_viewed && self.is_remote && self.local_config.remote.local_echo {
                        let is_alt = replica.vt.terminal().is_alt_screen();
                        if is_alt {
                            replica.local_echo.reset_to_probing();
                        } else if replica.local_echo.needs_reconciliation()
                            && replica.ensure_frame_fresh().is_ok()
                            && let Some(frame) = replica.last_frame.as_ref()
                        {
                            replica.local_echo.reconcile_with_frame(frame, false, now);
                        }
                    }
                    if is_viewed {
                        if self.search.visible
                            && !self.search.field.text.is_empty()
                            && replica.overlay.search.dirty_after.is_none()
                        {
                            replica.overlay.search.dirty_after =
                                Some(now + Duration::from_millis(200));
                        }
                        self.clear_active_url_hover_on_content_change(&mut effects.actions);
                        self.refresh_active_sync_hold(now);
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            WireFrame::PtyResizeEvent {
                tab_id,
                seq,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
            } => {
                self.tab_sizes.insert(
                    tab_id.clone(),
                    TabGridSize {
                        cols,
                        rows,
                        cell_w_px,
                        cell_h_px,
                    },
                );
                if self.last_sent_resize.as_ref().is_some_and(|(tid, c, r, cw, ch)| {
                    tid == &tab_id
                        && (*c != cols
                            || *r != rows
                            || *cw != cell_w_px.max(1)
                            || *ch != cell_h_px.max(1))
                }) {
                    self.last_sent_resize = None;
                }

                let gap = seq > 0
                    && self
                        .replicas
                        .get(&tab_id)
                        .is_some_and(|r| r.last_seq > 0 && seq > r.last_seq.saturating_add(1));
                if gap {
                    tracing::warn!(
                        tab_id = %tab_id,
                        seq,
                        "PtyResizeEvent sequence gap detected; dropping replica and requesting resync"
                    );
                    self.handle_seq_gap(&tab_id, &mut effects);
                    return Ok(effects);
                }

                if let Some(replica) = self.replicas.get_mut(&tab_id)
                    && (seq > replica.last_seq
                        || (seq == 0 && (replica.cols != cols || replica.rows != rows)))
                {
                    let prev_alt = replica.vt.terminal().is_alt_screen();
                    let _ = replica.vt.terminal_mut().resize(
                        cols.max(1),
                        rows.max(1),
                        cell_w_px.max(1),
                        cell_h_px.max(1),
                    );
                    replica.overlay.search.compiled_key = None;
                    replica.reconcile_selection_after_mutation(prev_alt);
                    replica.cols = cols;
                    replica.rows = rows;
                    replica.cell_w_px = cell_w_px.max(1);
                    replica.cell_h_px = cell_h_px.max(1);
                    replica.clear_smooth_scroll();
                    let _ = replica.sync_viewport_scroll_from_vt();
                    if seq > replica.last_seq {
                        replica.last_seq = seq;
                    }
                    replica.viewport_gen = replica.viewport_gen.saturating_add(1);
                    replica.render_dirty = true;
                    replica.local_echo.reset_to_probing();
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        if self.search.visible {
                            self.run_search_now(true);
                        }
                        self.clear_active_url_hover_on_content_change(&mut effects.actions);
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            WireFrame::SnapshotChunk {
                tab_id,
                sync_id,
                snapshot_seq,
                phase,
                data,
            } => {
                self.handle_snapshot_chunk(tab_id, sync_id, snapshot_seq, phase, &data, &mut effects)?;
            }
            WireFrame::FormatterSync {
                tab_id,
                sync_id,
                seq,
                cols,
                rows,
                data,
            } => {
                self.handle_formatter_sync(tab_id, sync_id, seq, cols, rows, &data, &mut effects)?;
            }
            WireFrame::PtyInput { .. } | WireFrame::AttachmentUpload { .. } => {}
        }

        Ok(effects)
    }

    pub(super) fn handle_server_control(
        &mut self,
        ctrl: ServerControl,
        effects: &mut ViewEffects,
    ) -> Result<(), ClientViewError> {
        match ctrl {
            ServerControl::Welcome {
                protocol_version,
                vt_build_id,
                server_version,
                server_pid,
                server_instance_id,
                resize_pull_scrollback,
                scrollback_max_bytes,
                continuation_max_bytes,
                is_local,
                conpty_fallback,
                client_id,
                search_url_template: _,
                auto_attached_tab_id,
                server_os,
                max_attachment_bytes,
                theme: _,
                host_config,
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(ClientViewError::ProtocolVersionMismatch {
                        expected: PROTOCOL_VERSION,
                        actual: protocol_version,
                    });
                }

                let instance_changed = !server_instance_id.is_empty()
                    && self
                        .last_server_instance_id
                        .as_deref()
                        .is_some_and(|prev| !prev.is_empty() && prev != server_instance_id);
                let pid_changed = self
                    .last_server_pid
                    .is_some_and(|prev| prev != server_pid);
                let server_restarted = instance_changed || pid_changed;

                self.connected = true;
                self.client_id = Some(client_id);
                self.server_version = Some(server_version);
                self.server_pid = Some(server_pid);
                self.server_os = server_os;
                self.max_attachment_bytes = max_attachment_bytes;
                self.last_server_pid = Some(server_pid);
                if !server_instance_id.is_empty() {
                    self.last_server_instance_id = Some(server_instance_id);
                } else if pid_changed {
                    self.last_server_instance_id = None;
                }
                self.resize_pull_scrollback = resize_pull_scrollback;
                self.scrollback_max_bytes = scrollback_max_bytes;
                self.continuation_max_bytes = if continuation_max_bytes > 0 {
                    continuation_max_bytes
                } else {
                    DEFAULT_CONTINUATION_MAX_BYTES
                };
                self.is_remote = !is_local || !self.client_kind.is_local();
                if self.is_remote {
                    if let Some(hc) = host_config {
                        self.apply_remote_host_config(*hc);
                    } else {
                        self.remote_host_config = None;
                        self.clamp_ssh_popover_state();
                    }
                } else {
                    self.remote_host_config = None;
                }
                self.conpty_fallback = conpty_fallback;
                let vt_mismatch = vt_build_id != dorat_vt::vt_build_id();
                let build_mismatch = self
                    .server_version
                    .as_deref()
                    .is_some_and(|v| !v.is_empty() && v != dorat_core::DORAT_BUILD_VERSION);
                self.vt_build_mismatch = vt_mismatch;
                self.version_skew_notice = vt_mismatch || build_mismatch;
                if build_mismatch {
                    tracing::warn!(
                        server_version = self.server_version.as_deref().unwrap_or(""),
                        client_version = dorat_core::DORAT_BUILD_VERSION,
                        server_pid,
                        "connected to an older/mismatched dorat server build; restart server when idle"
                    );
                }
                self.attached_tab_id = None;
                self.pending_auto_attached_tab_id = auto_attached_tab_id;
                self.last_sent_resize = None;

                if server_restarted {
                    tracing::info!(
                        server_pid,
                        server_instance_id = self.last_server_instance_id.as_deref().unwrap_or(""),
                        "server restart detected on Welcome; wiping stale replicas"
                    );
                    self.replicas.clear();
                    self.background_lru.clear();
                    self.pending_new_tab = None;
                    self.sync_hold = SyncOutputHold::None;
                    if let Some(tab_id) = self.viewed_tab_id.clone() {
                        if self.pending_auto_attached_tab_id.as_deref() == Some(tab_id.as_str()) {
                            self.attached_tab_id = Some(tab_id);
                        } else {
                            self.emit_attach_for_tab(&tab_id, None, &mut effects.outbound);
                            self.attached_tab_id = Some(tab_id);
                        }
                    }
                } else {
                    // Re-apply authoritative Welcome options onto any warm replicas.
                    for replica in self.replicas.values_mut() {
                        let term = replica.vt.terminal_mut();
                        let _ = term.set_resize_pull_scrollback(self.resize_pull_scrollback);
                        let _ = term.set_scrollback_max_bytes(self.scrollback_max_bytes);
                        let _ = term.set_continuation_max_bytes(self.continuation_max_bytes);
                    }
                }

                self.mark_dirty();
                effects.push_control(&ClientControl::QueryServerStatus);
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::StateSnapshot {
                workspaces,
                tabs,
                tab_sizes,
                active_workspace_id,
                closed_tab_count,
            } => {
                self.workspaces = workspaces;
                if let Some(drag) = &self.pointer.drag_tab
                    && let Some(target_idx) = drag.last_target_idx
                    && let Some(ws) = self
                        .workspaces
                        .iter_mut()
                        .find(|w| w.id == drag.workspace_id)
                    && let Some(cur_idx) = ws.tab_ids.iter().position(|id| id == &drag.tab_id)
                {
                    let moved = ws.tab_ids.remove(cur_idx);
                    let insert_at = target_idx.min(ws.tab_ids.len());
                    ws.tab_ids.insert(insert_at, moved);
                }
                self.tabs = tabs.into_iter().map(|t| (t.id.clone(), t)).collect();
                self.tab_sizes = tab_sizes;
                self.closed_tab_count = closed_tab_count;

                // Withdraw notification slots for any tabs that disappeared from server state.
                let stale_slot_tabs: Vec<TabId> = self
                    .delivered_notification_slots
                    .keys()
                    .filter(|tid| !self.tabs.contains_key(*tid))
                    .cloned()
                    .collect();
                for tid in stale_slot_tabs {
                    self.withdraw_tab_notification_slots(&tid, &mut effects.actions);
                }

                // Auto-dismiss ConfirmCloseTab if the target tab no longer exists.
                if let ActiveModal::ConfirmCloseTab { tab_id, .. } = self.overlays.modal()
                    && !self.tabs.contains_key(tab_id)
                {
                    self.replace_active_modal(ActiveModal::None, effects);
                }

                if let ActiveModal::WorkspaceIconPicker { workspace_id, .. } = self.overlays.modal()
                    && !self.workspaces.iter().any(|w| w.id == *workspace_id)
                {
                    self.replace_active_modal(ActiveModal::None, effects);
                }
                {
                    let workspaces = &self.workspaces;
                    let tabs = &self.tabs;
                    self.overlays.prune_missing_entities(
                        |id| workspaces.iter().any(|w| w.id == id),
                        |id| tabs.contains_key(id),
                    );
                }

                // Prune dead replicas no longer present on the server.
                self.replicas.retain(|tid, _| self.tabs.contains_key(tid));
                self.background_lru.retain(|tid| self.tabs.contains_key(tid));

                // First confirmed remote StateSnapshot completes login, dismisses the
                // connecting modal, and commits any pending save/clear remember preference.
                if self.is_remote && !self.initial_remote_login_completed {
                    self.initial_remote_login_completed = true;
                    self.switching_to_local = false;
                    self.allow_edit_url_on_fail = false;
                    self.remote_login_return_on_fail = None;
                    self.last_remote_stop = None;
                    self.last_remote_connect_failed = None;
                    self.clear_remote_login_draft();
                    if matches!(*self.overlays.modal(), ActiveModal::RemoteConnecting { .. }) {
                        self.replace_active_modal(ActiveModal::None, effects);
                    }
                    self.commit_pending_remember_choice(effects);
                } else if !self.is_remote
                    && matches!(
                        *self.overlays.modal(),
                        ActiveModal::RemoteConnecting {
                            stage: RemoteConnectStage::StartingLocal,
                            ..
                        }
                    )
                {
                    self.switching_to_local = false;
                    self.replace_active_modal(ActiveModal::None, effects);
                }

                // Consume one-shot 0-RTT auto-attached tab id from Welcome.
                let auto_attached = self.pending_auto_attached_tab_id.take();

                // Honor persisted `StateSnapshot.active_workspace_id` ONLY on the very first
                // snapshot; subsequent snapshots strictly preserve independent per-window focus.
                let is_first_snapshot = !self.first_snapshot_applied;
                self.first_snapshot_applied = true;
                if is_first_snapshot
                    && self.viewed_workspace_id.is_none()
                    && let Some(ref persisted_ws) = active_workspace_id
                    && self.workspaces.iter().any(|w| w.id == *persisted_ws)
                {
                    self.viewed_workspace_id = Some(persisted_ws.clone());
                }

                // Independent per-window view selection (Decision 2A).
                let ws_still_exists = self
                    .viewed_workspace_id
                    .as_deref()
                    .is_some_and(|id| self.workspaces.iter().any(|w| w.id == id));
                if !ws_still_exists {
                    self.viewed_workspace_id = self.workspaces.first().map(|w| w.id.clone());
                }

                if let Some(inline) = self.overlays.inline_tab_rename() {
                    let still_in_viewed_ws = self.tabs.get(&inline.tab_id).is_some_and(|t| {
                        Some(t.workspace_id.as_str()) == self.viewed_workspace_id.as_deref()
                    });
                    if !still_in_viewed_ws {
                        let _ = self.overlays.take_inline_rename();
                    }
                }
                if let Some(menu) = self.overlays.context_menu()
                    && let ContextMenuKind::Tab { ref tab_id, .. } = menu.kind
                {
                    let still_in_viewed_ws = self.tabs.get(tab_id).is_some_and(|t| {
                        Some(t.workspace_id.as_str()) == self.viewed_workspace_id.as_deref()
                    });
                    if !still_in_viewed_ws {
                        let _ = self.overlays.take_context_menu();
                    }
                }

                if self.workspaces.is_empty() {
                    if let Some(wrong_tab) = auto_attached {
                        effects.push_control(&ClientControl::DetachTab { tab_id: wrong_tab });
                    }
                    self.viewed_workspace_id = None;
                    self.viewed_tab_id = None;
                    self.attached_tab_id = None;
                    self.pending_new_tab = None;
                    self.last_sent_resize = None;
                    self.sync_hold = SyncOutputHold::None;
                    self.clear_url_hover_into(&mut effects.actions);
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                    return Ok(());
                }

                let pending_created_tab =
                    if let Some((ref pending_ws, ref prev_ids)) = self.pending_new_tab {
                        if self.viewed_workspace_id.as_deref() == Some(pending_ws.as_str()) {
                            self.workspaces
                                .iter()
                                .find(|w| w.id == *pending_ws)
                                .and_then(|ws| {
                                    ws.tab_ids
                                        .iter()
                                        .find(|id| !prev_ids.contains(*id))
                                        .cloned()
                                })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                if pending_created_tab.is_some()
                    || self
                        .pending_new_tab
                        .as_ref()
                        .is_some_and(|(ws_id, _)| !self.workspaces.iter().any(|w| w.id == *ws_id))
                {
                    self.pending_new_tab = None;
                }

                let desired_tab = if let Some(created) = pending_created_tab {
                    Some(created)
                } else {
                    self.viewed_workspace_id
                        .as_deref()
                        .and_then(|wid| self.workspaces.iter().find(|w| w.id == wid))
                        .and_then(|ws| {
                            if let Some(cur) = self.viewed_tab_id.as_deref()
                                && ws.tab_ids.iter().any(|id| id == cur)
                            {
                                return Some(cur.to_string());
                            }
                            if let Some(last) = ws.last_active_tab_id.as_deref()
                                && ws.tab_ids.iter().any(|id| id == last)
                            {
                                return Some(last.to_string());
                            }
                            ws.tab_ids.first().cloned()
                        })
                };

                let tab_changed = desired_tab != self.viewed_tab_id;
                if tab_changed {
                    let prev_tab = self.viewed_tab_id.take();
                    self.viewed_tab_id = desired_tab.clone();
                    self.last_sent_resize = None;
                    self.sync_hold = SyncOutputHold::None;
                    self.pointer.wheel_notch_accum = 0.0;
                    if let Some(old_id) = prev_tab {
                        if let Some(old_replica) = self.replicas.get_mut(&old_id) {
                            old_replica.clear_selection_mode(false);
                            old_replica.local_echo.reset_to_probing();
                            old_replica.clear_smooth_scroll();
                            self.push_background_lru(old_id, &mut effects.outbound);
                        } else if self.attached_tab_id.as_deref() == Some(old_id.as_str()) {
                            effects.push_control(&ClientControl::DetachTab { tab_id: old_id });
                        }
                    }
                    if let Some(new_id) = desired_tab.as_deref() {
                        self.remove_from_lru(new_id);
                        if let Some(new_replica) = self.replicas.get_mut(new_id) {
                            new_replica.local_echo.reset_to_probing();
                            new_replica.clear_smooth_scroll();
                            let _ = new_replica.sync_viewport_scroll_from_vt();
                        }
                    }
                    self.reconcile_search_if_stale(false);
                    self.refresh_active_sync_hold(Instant::now());
                }

                if let Some(tab_id) = self.viewed_tab_id.clone() {
                    if auto_attached.as_deref() == Some(tab_id.as_str()) {
                        // Server already auto-attached this tab on Hello (0-RTT); skip redundant
                        // AttachTab while still emitting SetFocus when this window is focused.
                        self.attached_tab_id = Some(tab_id.clone());
                        if self.focused {
                            effects.push_control(&ClientControl::SetFocus {
                                tab_id: Some(tab_id),
                                focused: true,
                            });
                        }
                    } else {
                        if let Some(wrong_tab) = auto_attached {
                            effects.push_control(&ClientControl::DetachTab { tab_id: wrong_tab });
                        }
                        let needs_attach = self.attached_tab_id.as_deref()
                            != Some(tab_id.as_str())
                            || !self.replicas.contains_key(&tab_id);
                        if needs_attach {
                            self.emit_attach_for_tab(&tab_id, None, &mut effects.outbound);
                            if self.focused {
                                effects.push_control(&ClientControl::SetFocus {
                                    tab_id: Some(tab_id.clone()),
                                    focused: true,
                                });
                            }
                            self.attached_tab_id = Some(tab_id);
                        }
                    }
                } else {
                    if let Some(wrong_tab) = auto_attached {
                        effects.push_control(&ClientControl::DetachTab { tab_id: wrong_tab });
                    }
                    self.attached_tab_id = None;
                    if tab_changed && self.focused {
                        effects.push_control(&ClientControl::SetFocus {
                            tab_id: None,
                            focused: true,
                        });
                    }
                }

                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::TabResized {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                seq: _,
            } => {
                // Control-plane `TabResized` is strictly metadata-only: NEVER call
                // `replica.vt.terminal_mut().resize(...)` out-of-band here! Only ordered
                // data-plane frames (`PtyResizeEvent`, `SnapshotPhase::Ready`, `FormatterSync`)
                // may resize a live replica VT.
                self.tab_sizes.insert(
                    tab_id.clone(),
                    TabGridSize {
                        cols,
                        rows,
                        cell_w_px,
                        cell_h_px,
                    },
                );
                if self.last_sent_resize.as_ref().is_some_and(|(tid, c, r, cw, ch)| {
                    tid == &tab_id
                        && (*c != cols
                            || *r != rows
                            || *cw != cell_w_px.max(1)
                            || *ch != cell_h_px.max(1))
                }) {
                    self.last_sent_resize = None;
                }
                if self.viewed_tab_id.as_deref() == Some(tab_id.as_str())
                    && !self.replicas.contains_key(&tab_id)
                {
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::TabExited {
                tab_id,
                code,
                signal,
                auto_closed,
            } => {
                if auto_closed {
                    self.withdraw_tab_notification_slots(&tab_id, &mut effects.actions);
                    if let ActiveModal::ConfirmCloseTab {
                        tab_id: modal_tid, ..
                    } = self.overlays.modal()
                        && modal_tid == &tab_id
                    {
                        self.replace_active_modal(ActiveModal::None, effects);
                    }
                    self.replicas.remove(&tab_id);
                    self.remove_from_lru(&tab_id);
                    self.tabs.remove(&tab_id);
                    for ws in &mut self.workspaces {
                        ws.tab_ids.retain(|id| id != &tab_id);
                    }
                    if self.attached_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.attached_tab_id = None;
                    }
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.sync_hold = SyncOutputHold::None;
                    }
                } else if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    tab.exit_state = TabExitState::ExitedAbnormal { code, signal };
                }
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::TabAttention { tab_id, attention } => {
                if let Some(tab) = self.tabs.get_mut(&tab_id) {
                    tab.attention = attention;
                }
                if attention {
                    effects.actions.push(ClientAction::Bell);
                } else {
                    self.withdraw_tab_notification_slots(&tab_id, &mut effects.actions);
                }
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::TabStatus {
                tab_id,
                status,
                runtime_status,
            } => {
                if !matches!(
                    status,
                    TabAgentStatus::Blocked | TabAgentStatus::Done | TabAgentStatus::Error
                ) {
                    self.withdraw_tab_notification_slots_prefix(
                        &tab_id,
                        "dorat-agent-",
                        &mut effects.actions,
                    );
                }
                if !matches!(
                    runtime_status.task_state,
                    TaskState::Blocked | TaskState::Done | TaskState::Error
                ) {
                    self.withdraw_tab_notification_slots_prefix(
                        &tab_id,
                        "dorat-task-",
                        &mut effects.actions,
                    );
                }
                if let Some(tab) = self.tabs.get_mut(&tab_id)
                    && (tab.agent_status != status || tab.runtime_status != runtime_status)
                {
                    tab.agent_status = status;
                    tab.runtime_status = runtime_status;
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::DesktopNotification {
                tab_id,
                title,
                body,
                subtitle,
                slot_id,
                category: _,
            } => {
                if let Some(ref slot) = slot_id {
                    self.record_delivered_notification_slot(&tab_id, slot);
                }
                effects.actions.push(ClientAction::Notify {
                    tab_id,
                    title,
                    subtitle,
                    body,
                    slot_id,
                });
            }
            ServerControl::TabReopened {
                workspace_id,
                tab_id,
                closed_tab_count,
            } => {
                self.closed_tab_count = closed_tab_count;
                self.viewed_workspace_id = Some(workspace_id);
                let out = self.select_tab(tab_id);
                effects.outbound.extend(out);
                effects.actions.extend(self.drain_pending_actions());
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::AttachmentUploaded {
                request_id,
                tab_id,
                remote_path: _,
                escaped_path,
            } => {
                if let Some((batch_id, slot_idx)) =
                    self.attachment_request_to_batch.remove(&request_id)
                {
                    let ready = if let Some(batch) = self.pending_attachment_batches.get_mut(&batch_id) {
                        if batch.tab_id == tab_id && slot_idx < batch.slots.len() {
                            batch.slots[slot_idx] = Some(escaped_path);
                        }
                        batch.remaining = batch.remaining.saturating_sub(1);
                        batch.remaining == 0
                    } else {
                        false
                    };
                    if ready {
                        self.settle_attachment_batch(batch_id, effects);
                    }
                }
            }
            ServerControl::AttachmentUploadFailed {
                request_id,
                tab_id: _,
                code,
                message,
            } => {
                let lang = self.resolved_language();
                let formatted = if code == "unsafe_shell_path" {
                    t(lang, StrKey::AttachmentUnsafeShellPath).to_string()
                } else {
                    tf(
                        lang,
                        StrKey::AttachmentUploadFailed,
                        &[("reason", message.as_str())],
                    )
                };
                if let Some((batch_id, _slot_idx)) =
                    self.attachment_request_to_batch.remove(&request_id)
                {
                    let ready = if let Some(batch) = self.pending_attachment_batches.get_mut(&batch_id) {
                        if batch.first_error.is_none() {
                            batch.first_error = Some(formatted);
                        }
                        batch.remaining = batch.remaining.saturating_sub(1);
                        batch.remaining == 0
                    } else {
                        false
                    };
                    if ready {
                        self.settle_attachment_batch(batch_id, effects);
                    }
                } else {
                    self.show_attachment_error(formatted, effects);
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::ClipboardWrite { tab_id: _, text } => {
                effects.actions.push(ClientAction::CopyClipboard(text));
            }
            ServerControl::ResyncRequired { tab_id, .. } => {
                if tab_id.is_empty() {
                    self.replicas.clear();
                    self.background_lru.clear();
                    self.attached_tab_id = None;
                    self.last_sent_resize = None;
                    self.sync_hold = SyncOutputHold::None;
                    if let Some(viewed) = self.viewed_tab_id.clone() {
                        self.emit_attach_for_tab(&viewed, None, &mut effects.outbound);
                        self.attached_tab_id = Some(viewed);
                    }
                } else {
                    self.replicas.remove(&tab_id);
                    self.remove_from_lru(&tab_id);
                    if self.attached_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.attached_tab_id = None;
                    }
                    if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                        self.sync_hold = SyncOutputHold::None;
                        self.emit_attach_for_tab(&tab_id, None, &mut effects.outbound);
                        self.attached_tab_id = Some(tab_id);
                    }
                }
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::OpenNewWindow => {
                effects.actions.push(ClientAction::OpenNewWindow);
            }
            ServerControl::ServerStatusReport {
                local_clients,
                remote_clients,
                remote_enabled,
                remote_listen_addr,
                conpty_fallback,
                remote_tunnel,
                remote_tunnel_logs,
                ..
            } => {
                let new_connected_clients = local_clients + remote_clients;
                let new_remote_listening = if remote_enabled {
                    remote_listen_addr
                } else {
                    None
                };
                let changed = self.connected_clients != new_connected_clients
                    || self.remote_listening != new_remote_listening
                    || self.conpty_fallback != conpty_fallback
                    || self.remote_tunnel != remote_tunnel
                    || self.remote_tunnel_logs != remote_tunnel_logs;
                if changed {
                    self.connected_clients = new_connected_clients;
                    self.remote_listening = new_remote_listening;
                    self.conpty_fallback = conpty_fallback;
                    self.remote_tunnel = remote_tunnel;
                    self.remote_tunnel_logs = remote_tunnel_logs;
                    if self.is_remote_status_visible() {
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            ServerControl::RemoteTunnelStatus { state, logs } => {
                let changed = self.remote_tunnel != state || self.remote_tunnel_logs != logs;
                if changed {
                    self.remote_tunnel = state;
                    self.remote_tunnel_logs = logs;
                    if self.is_remote_status_visible() {
                        self.mark_dirty();
                        effects.actions.push(ClientAction::Redraw);
                    }
                }
            }
            ServerControl::HistoryEncryptionStatus { paused } => {
                if self.history_encryption_paused != paused {
                    self.history_encryption_paused = paused;
                    let lang = self.resolved_language();
                    let warning = t(lang, StrKey::SettingsHistoryEncryptPausedWarning);
                    if paused {
                        self.status_message = Some(warning.to_string());
                    } else if self.status_message.as_deref() == Some(warning) {
                        self.status_message = None;
                    }
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::Error { code, message } => {
                if code == "workspace_not_empty" {
                    let lang = self.resolved_language();
                    self.overlays.set_popover(PopoverKind::None);
                    self.replace_active_modal(
                        ActiveModal::Notice {
                            title: t(lang, StrKey::ModalCannotDeleteWorkspaceTitle).to_string(),
                            message: message.clone(),
                        },
                        effects,
                    );
                }
                self.status_message = Some(format!("{code}: {message}"));
                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            ServerControl::Pong { .. } => {}
            ServerControl::ThemeChanged { .. } => {}
            ServerControl::HostConfigChanged { config } => {
                if self.is_remote {
                    self.apply_remote_host_config(config);
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            ServerControl::ServerShuttingDown { reason } => {
                if self.is_remote {
                    let stop_reason = match reason.as_str() {
                        "remote_disabled" => RemoteStopReason::RemoteDisabled,
                        "password_changed" | "credentials_revoked" => {
                            RemoteStopReason::CredentialsRevoked
                        }
                        _ => RemoteStopReason::HostStopped,
                    };
                    self.handle_remote_stopped(stop_reason, effects);
                }
            }
        }
        Ok(())
    }

    pub(super) fn handle_snapshot_chunk(
        &mut self,
        tab_id: TabId,
        sync_id: u64,
        snapshot_seq: u64,
        phase: SnapshotPhase,
        data: &[u8],
        effects: &mut ViewEffects,
    ) -> Result<(), ClientViewError> {
        if !self.is_tab_subscribed(&tab_id) {
            tracing::debug!(
                tab_id = %tab_id,
                ?phase,
                "dropping late SnapshotChunk for unsubscribed/detached tab"
            );
            return Ok(());
        }

        match phase {
            SnapshotPhase::Ready => {
                let max_cont = self.continuation_max_bytes.max(DEFAULT_CONTINUATION_MAX_BYTES);
                let mut restore = match SnapshotRestore::from_ready_chunk(data, true, max_cont) {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!(
                            tab_id = %tab_id,
                            error = %e,
                            "snapshot Ready chunk decode failed; falling back to FormatterSync"
                        );
                        self.replicas.remove(&tab_id);
                        self.remove_from_lru(&tab_id);
                        if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
                            self.clear_active_url_hover_on_content_change(&mut effects.actions);
                            self.sync_hold = SyncOutputHold::None;
                            self.emit_attach_for_tab_with_snapshot(
                                &tab_id,
                                None,
                                false,
                                &mut effects.outbound,
                            );
                            self.attached_tab_id = Some(tab_id);
                            self.mark_dirty();
                            effects.actions.push(ClientAction::Redraw);
                        } else {
                            effects.push_control(&ClientControl::DetachTab { tab_id });
                        }
                        return Ok(());
                    }
                };

                // Immediately re-apply Welcome state-affecting options.
                {
                    let term = restore.terminal_mut();
                    term.set_resize_pull_scrollback(self.resize_pull_scrollback)?;
                    term.set_scrollback_max_bytes(self.scrollback_max_bytes)?;
                    term.set_continuation_max_bytes(self.continuation_max_bytes)?;
                    // Decision 4A: immediately override `.default` with local theme colors
                    // without clobbering any dynamic OSC 4/10/11 overrides!
                    let vt_colors = self.vt_theme_colors();
                    term.apply_default_theme(&vt_colors)?;
                }

                let (cw, ch) = self
                    .tab_sizes
                    .get(&tab_id)
                    .map(|s| (s.cell_w_px, s.cell_h_px))
                    .unwrap_or_else(|| self.fallback_cell_px());

                let mut replica = TabReplica::from_snapshot_restore(
                    restore,
                    sync_id,
                    snapshot_seq,
                    cw,
                    ch,
                )?;
                sync_replica_cursor_and_overscan(&mut replica, &self.local_config);
                let (cols, rows) = (replica.cols, replica.rows);
                self.tab_sizes.insert(
                    tab_id.clone(),
                    TabGridSize {
                        cols,
                        rows,
                        cell_w_px: cw,
                        cell_h_px: ch,
                    },
                );

                self.replicas.insert(tab_id.clone(), replica);
                if self.viewed_tab_id.as_deref() != Some(tab_id.as_str()) {
                    self.push_background_lru(tab_id.clone(), &mut effects.outbound);
                } else {
                    self.clear_active_url_hover_on_content_change(&mut effects.actions);
                    self.remove_from_lru(&tab_id);
                    self.enforce_replica_cap(&mut effects.outbound);
                    if self.search.visible {
                        self.run_search_now(true);
                    }
                    self.sync_hold = SyncOutputHold::None;
                    self.refresh_active_sync_hold(Instant::now());
                }

                self.mark_dirty();
                effects.actions.push(ClientAction::Redraw);
            }
            SnapshotPhase::HistoryRecord => {
                let mut refresh_viewed = false;
                if let Some(replica) = self.replicas.get_mut(&tab_id)
                    && replica.active_sync_id == Some(sync_id)
                {
                    let prev_alt = replica.vt.terminal().is_alt_screen();
                    let finished = match &mut replica.vt {
                        ReplicaVt::Restoring(sr) => match sr.decode_history_record(data) {
                            Ok(done) => done,
                            Err(e) => {
                                tracing::warn!(
                                    tab_id = %tab_id,
                                    error = %e,
                                    "snapshot history chunk decode failed; keeping ready screen"
                                );
                                true
                            }
                        },
                        ReplicaVt::Live(_) | ReplicaVt::Transitioning => false,
                    };
                    if finished {
                        replica.promote_to_live_if_restoring();
                        replica.active_sync_id = None;
                    }
                    replica.overlay.search.compiled_key = None;
                    replica.reconcile_selection_after_mutation(prev_alt);
                    let _ = replica.sync_viewport_scroll_from_vt();
                    replica.viewport_gen = replica.viewport_gen.saturating_add(1);
                    replica.render_dirty = true;
                    refresh_viewed = self.viewed_tab_id.as_deref() == Some(tab_id.as_str());
                }
                if refresh_viewed {
                    if self.search.visible {
                        self.run_search_now(true);
                    }
                    self.clear_active_url_hover_on_content_change(&mut effects.actions);
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
            SnapshotPhase::Finish => {
                let mut refresh_viewed = false;
                if let Some(replica) = self.replicas.get_mut(&tab_id)
                    && replica.active_sync_id == Some(sync_id)
                {
                    replica.promote_to_live_if_restoring();
                    replica.active_sync_id = None;
                    let _ = replica.sync_viewport_scroll_from_vt();
                    replica.viewport_gen = replica.viewport_gen.saturating_add(1);
                    replica.render_dirty = true;
                    refresh_viewed = self.viewed_tab_id.as_deref() == Some(tab_id.as_str());
                }
                if refresh_viewed {
                    if self.search.visible {
                        self.run_search_now(true);
                    }
                    self.clear_active_url_hover_on_content_change(&mut effects.actions);
                    self.mark_dirty();
                    effects.actions.push(ClientAction::Redraw);
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_formatter_sync(
        &mut self,
        tab_id: TabId,
        sync_id: u64,
        seq: u64,
        cols: u16,
        rows: u16,
        data: &[u8],
        effects: &mut ViewEffects,
    ) -> Result<(), ClientViewError> {
        if !self.is_tab_subscribed(&tab_id) {
            tracing::debug!(
                tab_id = %tab_id,
                "dropping late FormatterSync for unsubscribed/detached tab"
            );
            return Ok(());
        }

        let (cw, ch) = self
            .tab_sizes
            .get(&tab_id)
            .map(|s| (s.cell_w_px, s.cell_h_px))
            .unwrap_or_else(|| self.fallback_cell_px());

        let mut term = Terminal::new(
            TerminalConfig {
                cols: cols.max(1),
                rows: rows.max(1),
                cell_w_px: cw.max(1),
                cell_h_px: ch.max(1),
                scrollback_max_bytes: self.scrollback_max_bytes,
                continuation_max_bytes: self.continuation_max_bytes,
                resize_pull_scrollback: self.resize_pull_scrollback,
                enable_write_pty: false,
                is_dark: self.resolved_theme.is_dark(),
            },
            None,
        )?;
        let vt_colors = self.vt_theme_colors();
        term.apply_default_theme(&vt_colors)?;
        term.vt_write(data);

        let mut replica = TabReplica::from_live_terminal(term, Some(sync_id), seq, cw, ch)?;
        sync_replica_cursor_and_overscan(&mut replica, &self.local_config);
        self.tab_sizes.insert(
            tab_id.clone(),
            TabGridSize {
                cols: cols.max(1),
                rows: rows.max(1),
                cell_w_px: cw.max(1),
                cell_h_px: ch.max(1),
            },
        );
        self.replicas.insert(tab_id.clone(), replica);
        if self.viewed_tab_id.as_deref() != Some(tab_id.as_str()) {
            self.push_background_lru(tab_id.clone(), &mut effects.outbound);
        } else {
            if self.search.visible {
                self.run_search_now(false);
            }
            self.clear_active_url_hover_on_content_change(&mut effects.actions);
            self.remove_from_lru(&tab_id);
            self.enforce_replica_cap(&mut effects.outbound);
            self.sync_hold = SyncOutputHold::None;
            self.refresh_active_sync_hold(Instant::now());
        }

        self.mark_dirty();
        effects.actions.push(ClientAction::Redraw);
        Ok(())
    }

}
