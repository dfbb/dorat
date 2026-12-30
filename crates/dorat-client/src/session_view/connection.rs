use std::time::Instant;

use dorat_core::grid::compute_desktop_target_grid;
use dorat_core::i18n::{StrKey, t};
use dorat_core::protocol::{ClientControl, ClientKind, RemoteTunnelState, ResizeReason, WireFrame};
use dorat_core::workspace::{TabId, WorkspaceId};

use super::{
    MAX_BACKGROUND_LRU_REPLICAS, MAX_LIVE_REPLICAS, SyncOutputHold, ViewEffects,
    WindowSessionView, zeroize_string,
};
use crate::modals::{ActiveModal, RemoteLoginReturn, RemoteStopReason};
use crate::runtime::ClientAction;
use crate::text_field::TextFieldState;
use crate::transport::RemoteConnectStage;

impl WindowSessionView {
    /// Called when the underlying transport disconnects before automatic reconnect.
    pub fn on_disconnected(&mut self) {
        self.connected = false;
        self.connection_gen = self.connection_gen.wrapping_add(1).max(1);
        self.attached_tab_id = None;
        self.pending_auto_attached_tab_id = None;
        self.last_sent_resize = None;
        self.sync_hold = SyncOutputHold::None;
        self.clear_pending_attachments();
        let mut withdrawn = Vec::new();
        self.withdraw_all_notification_slots(&mut withdrawn);
        self.pending_actions.extend(withdrawn);
        for replica in self.replicas.values_mut() {
            replica.local_echo.reset_to_probing();
        }
        self.mark_dirty();
    }


    pub(super) fn remove_from_lru(&mut self, tab_id: &str) {
        self.background_lru.retain(|id| id != tab_id);
    }

    pub(super) fn push_background_lru(&mut self, tab_id: TabId, outbound: &mut Vec<WireFrame>) {
        if self.viewed_tab_id.as_deref() == Some(tab_id.as_str()) {
            return;
        }
        if !self.replicas.contains_key(&tab_id) {
            return;
        }
        self.remove_from_lru(&tab_id);
        self.background_lru.push_back(tab_id);
        self.enforce_replica_cap(outbound);
    }

    pub(super) fn enforce_replica_cap(&mut self, outbound: &mut Vec<WireFrame>) {
        while self.background_lru.len() > MAX_BACKGROUND_LRU_REPLICAS
            || self.replicas.len() > MAX_LIVE_REPLICAS
        {
            let Some(evicted) = self.background_lru.pop_front() else {
                break;
            };
            if self.viewed_tab_id.as_deref() == Some(evicted.as_str()) {
                continue;
            }
            if self.replicas.remove(&evicted).is_some()
                && let Ok(frame) =
                    WireFrame::client_control(&ClientControl::DetachTab { tab_id: evicted })
            {
                outbound.push(frame);
            }
        }
    }

    pub(super) fn compute_desktop_resize(
        &self,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> (u16, u16, u32, u32) {
        let target = compute_desktop_target_grid(view_px.0, view_px.1, cell_px.0, cell_px.1);
        let cw = cell_px.0.round().max(1.0) as u32;
        let ch = cell_px.1.round().max(1.0) as u32;
        (target.cols, target.rows, cw, ch)
    }

    pub(super) fn emit_attach_for_tab(
        &self,
        tab_id: &str,
        explicit_reason: Option<ResizeReason>,
        outbound: &mut Vec<WireFrame>,
    ) {
        self.emit_attach_for_tab_with_snapshot(
            tab_id,
            explicit_reason,
            self.prefer_snapshot(),
            outbound,
        );
    }

    pub(super) fn emit_attach_for_tab_with_snapshot(
        &self,
        tab_id: &str,
        explicit_reason: Option<ResizeReason>,
        prefer_snapshot: bool,
        outbound: &mut Vec<WireFrame>,
    ) {
        let last_seq = self.replicas.get(tab_id).map(|r| r.last_seq);
        let target_has_banner = self.tab_has_exit_banner(tab_id);
        let (cols, rows, cell_w_px, cell_h_px, reason) = if let Some(reason) = explicit_reason {
            let (c, r, cw, ch) = self.compute_grid_for_banner(target_has_banner);
            (Some(c), Some(r), Some(cw), Some(ch), Some(reason))
        } else if self.focused && self.client_kind.is_desktop() && self.viewport_geometry.is_some()
        {
            let (c, r, cw, ch) = self.compute_grid_for_banner(target_has_banner);
            (
                Some(c),
                Some(r),
                Some(cw),
                Some(ch),
                Some(ResizeReason::DesktopFocus),
            )
        } else {
            (None, None, None, None, None)
        };

        if let Ok(frame) = WireFrame::client_control(&ClientControl::AttachTab {
            tab_id: tab_id.to_string(),
            last_seq,
            prefer_snapshot,
            cols,
            rows,
            cell_w_px,
            cell_h_px,
            reason,
        }) {
            outbound.push(frame);
        }
    }

    /// Decision 3: focus transitions emit `SetFocus`, and on desktop focus gain emit
    /// `ResizeTab(..., ResizeReason::DesktopFocus)` with unscaled base cell pixels.
    pub fn on_focus_change(
        &mut self,
        focused: bool,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Vec<WireFrame> {
        self.focused = focused;
        if !focused {
            self.suppressed_key_ups.clear();
        }
        if focused {
            self.cursor_blink_epoch = Instant::now();
            if let Some(tab_id) = self.viewed_tab_id.clone() {
                let mut withdrawn = Vec::new();
                self.withdraw_tab_notification_slots(&tab_id, &mut withdrawn);
                self.pending_actions.extend(withdrawn);
            }
        }
        if self.font_preview.is_none() {
            self.viewport_geometry = Some(self.geometry_from_viewport_px(view_px, cell_px));
            self.last_sent_resize = None;
        }
        self.mark_dirty();

        let mut outbound = Vec::new();
        if let Ok(frame) = WireFrame::client_control(&ClientControl::SetFocus {
            tab_id: self.viewed_tab_id.clone(),
            focused,
        }) {
            outbound.push(frame);
        }

        if focused
            && self.client_kind.is_desktop()
            && self.font_preview.is_none()
            && let Some(tab_id) = self.viewed_tab_id.clone()
        {
            let (cols, rows, cell_w_px, cell_h_px) = self.compute_desktop_resize(view_px, cell_px);
            if let Ok(frame) = WireFrame::client_control(&ClientControl::ResizeTab {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason: ResizeReason::DesktopFocus,
            }) {
                outbound.push(frame);
            }
        }

        outbound
    }

    /// Switches the window's active tab, updating the bounded LRU (evicting & emitting
    /// `DetachTab` if live replicas exceed 3), attaching the new tab with embedded
    /// `ResizeReason::DesktopTabSwitch` dimensions when focused on desktop, and updating focus.
    pub fn select_tab(&mut self, tab_id: TabId) -> Vec<WireFrame> {
        self.last_sent_resize = None;
        self.sync_hold = SyncOutputHold::None;
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.suppressed_url_mouse_down = false;
        let _ = self.overlays.take_context_menu();
        self.pending_new_tab = None;
        self.cursor_blink_epoch = Instant::now();
        let mut withdrawn = Vec::new();
        self.withdraw_tab_notification_slots(&tab_id, &mut withdrawn);
        self.pending_actions.extend(withdrawn);
        self.mark_dirty();

        if let Some(meta) = self.tabs.get_mut(&tab_id) {
            self.viewed_workspace_id = Some(meta.workspace_id.clone());
            meta.attention = false;
        }

        let mut outbound = Vec::new();
        let prev = self.viewed_tab_id.replace(tab_id.clone());
        let switched_tab = prev.as_deref() != Some(tab_id.as_str());
        if let Some(old_id) = prev
            && old_id != tab_id
        {
            if let Some(old_replica) = self.replicas.get_mut(&old_id) {
                old_replica.clear_selection_mode(false);
                old_replica.local_echo.reset_to_probing();
                old_replica.clear_smooth_scroll();
                self.push_background_lru(old_id, &mut outbound);
            } else if self.attached_tab_id.as_deref() == Some(old_id.as_str())
                && let Ok(frame) =
                    WireFrame::client_control(&ClientControl::DetachTab { tab_id: old_id })
            {
                outbound.push(frame);
            }
        }
        if switched_tab {
            self.pointer.wheel_notch_accum = 0.0;
            self.reconcile_search_if_stale(false);
        }
        if let Some(new_replica) = self.replicas.get_mut(&tab_id) {
            new_replica.local_echo.reset_to_probing();
            new_replica.clear_smooth_scroll();
            let _ = new_replica.sync_viewport_scroll_from_vt();
        }
        self.remove_from_lru(&tab_id);
        self.enforce_replica_cap(&mut outbound);
        self.refresh_active_sync_hold(Instant::now());

        let attach_reason = if self.focused && self.client_kind.is_desktop() {
            Some(ResizeReason::DesktopTabSwitch)
        } else {
            None
        };
        self.emit_attach_for_tab(&tab_id, attach_reason, &mut outbound);
        self.attached_tab_id = Some(tab_id.clone());

        if self.focused
            && let Ok(frame) = WireFrame::client_control(&ClientControl::SetFocus {
                tab_id: Some(tab_id),
                focused: true,
            })
        {
            outbound.push(frame);
        }

        outbound
    }

    /// Switches the window's viewed workspace (Decision 2A: strictly independent per client).
    pub fn select_workspace(&mut self, ws_id: WorkspaceId) -> Vec<WireFrame> {
        let _ = self.overlays.dismiss_transient_overlays();
        self.pending_new_tab = None;
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.suppressed_url_mouse_down = false;
        self.last_sent_resize = None;
        self.mark_dirty();

        let target_tab = self
            .workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .and_then(|ws| {
                ws.last_active_tab_id
                    .as_deref()
                    .filter(|tid| ws.tab_ids.iter().any(|id| id == tid))
                    .map(str::to_string)
                    .or_else(|| ws.tab_ids.first().cloned())
            });

        self.viewed_workspace_id = Some(ws_id);

        if let Some(tab_id) = target_tab {
            return self.select_tab(tab_id);
        }

        // Empty named workspace: keep old tab warm in LRU (subject to cap), detach focus from any tab.
        let mut outbound = Vec::new();
        self.pointer.wheel_notch_accum = 0.0;
        if let Some(old_id) = self.viewed_tab_id.take() {
            if let Some(old_replica) = self.replicas.get_mut(&old_id) {
                old_replica.clear_selection_mode(false);
                old_replica.local_echo.reset_to_probing();
                old_replica.clear_smooth_scroll();
                self.push_background_lru(old_id, &mut outbound);
            } else if self.attached_tab_id.as_deref() == Some(old_id.as_str())
                && let Ok(frame) =
                    WireFrame::client_control(&ClientControl::DetachTab { tab_id: old_id })
            {
                outbound.push(frame);
            }
        }
        self.attached_tab_id = None;
        self.sync_hold = SyncOutputHold::None;
        if self.focused
            && let Ok(frame) = WireFrame::client_control(&ClientControl::SetFocus {
                tab_id: None,
                focused: true,
            })
        {
            outbound.push(frame);
        }
        outbound
    }

    /// Decision 3: focused desktop window resize emits `ResizeTab(..., ResizeReason::DesktopResize)`,
    /// deduplicated by `(tab_id, cols, rows, cell_w_px, cell_h_px)`.
    pub fn on_window_resize(
        &mut self,
        view_px: (f32, f32),
        cell_px: (f32, f32),
    ) -> Vec<WireFrame> {
        if self.font_preview.is_some() {
            self.mark_dirty();
            return Vec::new();
        }
        self.viewport_geometry = Some(self.geometry_from_viewport_px(view_px, cell_px));
        self.mark_dirty();

        let mut outbound = Vec::new();
        if self.focused
            && self.client_kind.is_desktop()
            && let Some(tab_id) = self.viewed_tab_id.clone()
        {
            let (cols, rows, cell_w_px, cell_h_px) = self.compute_desktop_resize(view_px, cell_px);
            let resize_key = (tab_id.clone(), cols, rows, cell_w_px, cell_h_px);
            if self.last_sent_resize.as_ref() == Some(&resize_key) {
                return outbound;
            }
            self.last_sent_resize = Some(resize_key);
            if let Ok(frame) = WireFrame::client_control(&ClientControl::ResizeTab {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason: ResizeReason::DesktopResize,
            }) {
                outbound.push(frame);
            }
        }
        outbound
    }

    /// Explicit `Fit` action (used in remote `⚙` popover) emits `ResizeTab(..., ManualFit)`.
    pub fn manual_fit(&mut self) -> Vec<WireFrame> {
        self.last_sent_resize = None;
        self.mark_dirty();

        let mut outbound = Vec::new();
        if let Some(tab_id) = self.viewed_tab_id.clone() {
            let (cols, rows, cell_w_px, cell_h_px) =
                self.compute_grid_for_banner(self.active_tab_has_exit_banner());
            if let Ok(frame) = WireFrame::client_control(&ClientControl::ResizeTab {
                tab_id,
                cols,
                rows,
                cell_w_px,
                cell_h_px,
                reason: ResizeReason::ManualFit,
            }) {
                outbound.push(frame);
            }
        }
        outbound
    }


    /// Wipes all remote workspaces, tabs, VT replicas, and local-echo state, parks the remote
    /// transport, and opens [`ActiveModal::RemoteServerStopped`].
    pub fn handle_remote_stopped(
        &mut self,
        reason: RemoteStopReason,
        effects: &mut ViewEffects,
    ) {
        if self.switching_to_local {
            return;
        }
        self.connected = false;
        self.client_id = None;
        self.attached_tab_id = None;
        self.pending_auto_attached_tab_id = None;
        self.last_sent_resize = None;
        self.sync_hold = SyncOutputHold::None;
        self.workspaces.clear();
        self.tabs.clear();
        self.tab_sizes.clear();
        self.viewed_workspace_id = None;
        self.viewed_tab_id = None;
        self.replicas.clear();
        self.background_lru.clear();
        self.overlays.reset_for_disconnect();
        self.pending_new_tab = None;
        self.closed_tab_count = 0;
        self.clear_pending_attachments();
        self.withdraw_all_notification_slots(&mut effects.actions);
        self.clear_url_hover_into(&mut effects.actions);
        self.clear_pending_remember_choice();
        self.allow_edit_url_on_fail = false;
        self.remote_login_return_on_fail = None;

        let lang = self.resolved_language();
        let host_display = self
            .remote_host_label
            .clone()
            .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string());
        self.last_remote_stop = Some((host_display.clone(), reason));
        self.replace_active_modal(
            ActiveModal::RemoteServerStopped {
                host_display,
                reason,
            },
            effects,
        );
        effects.actions.push(ClientAction::ParkRemoteTransport);
        effects.actions.push(ClientAction::Redraw);
    }

    /// Updates the in-flight remote connection stage (`Dialing`, `Authenticating`, `Syncing`,
    /// `StartingLocal`). Stale remote updates are ignored once `[Switch to Local]` starts.
    pub fn set_remote_connect_stage(&mut self, stage: RemoteConnectStage) {
        if self.switching_to_local && stage != RemoteConnectStage::StartingLocal {
            return;
        }
        let pct = stage.default_progress_pct();
        let is_remote = self.is_remote;
        let init_done = self.initial_remote_login_completed;
        match self.overlays.open_modal_mut() {
            Some(ActiveModal::RemoteConnecting {
                stage: cur_stage,
                progress_pct,
                ..
            }) => {
                if *cur_stage != stage || *progress_pct != pct {
                    *cur_stage = stage;
                    *progress_pct = pct;
                    self.mark_dirty();
                }
            }
            None if (is_remote && !init_done)
                || stage == RemoteConnectStage::StartingLocal =>
            {
                let lang = self.resolved_language();
                let host_display = if stage == RemoteConnectStage::StartingLocal {
                    t(lang, StrKey::CommonLocalServer).to_string()
                } else {
                    self.remote_host_label
                        .clone()
                        .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string())
                };
                let _ = self.overlays.replace_modal(ActiveModal::RemoteConnecting {
                    host_display,
                    stage,
                    progress_pct: pct,
                });
                self.mark_dirty();
            }
            _ => {}
        }
    }

    /// Transitions an initial remote connect failure into [`ActiveModal::RemoteConnectFailed`],
    /// leaving `remote_login.enc` untouched. Ignored if `[Switch to Local]` is already underway.
    pub fn set_remote_connect_failed(
        &mut self,
        summary: String,
        detail: String,
        retryable: bool,
    ) {
        if self.switching_to_local {
            return;
        }
        self.apply_remote_connect_failed(None, summary, detail, retryable);
    }

    /// Displays an explicit connection/startup failure (e.g., when local server startup fails
    /// after clicking `[Switch to Local]`), clearing `switching_to_local`.
    pub fn set_explicit_connect_failed(
        &mut self,
        summary: String,
        detail: String,
        retryable: bool,
    ) {
        let was_switching_to_local = std::mem::replace(&mut self.switching_to_local, false);
        let host_override = was_switching_to_local
            .then(|| t(self.resolved_language(), StrKey::CommonLocalServer).to_string());
        self.apply_remote_connect_failed(host_override, summary, detail, retryable);
    }

    pub(super) fn apply_remote_connect_failed(
        &mut self,
        host_override: Option<String>,
        summary: String,
        detail: String,
        retryable: bool,
    ) {
        self.clear_pending_remember_choice();
        let lang = self.resolved_language();
        let host_display = host_override.unwrap_or_else(|| {
            self.remote_host_label
                .clone()
                .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string())
        });
        let can_edit_url = self.allow_edit_url_on_fail;
        let return_to = self.remote_login_return_on_fail;
        self.last_remote_connect_failed = Some((
            host_display.clone(),
            summary.clone(),
            detail.clone(),
            retryable,
            can_edit_url,
            return_to,
        ));
        let mut eff = ViewEffects::default();
        self.replace_active_modal(
            ActiveModal::RemoteConnectFailed {
                host_display,
                summary,
                detail,
                retryable,
                can_edit_url,
                return_to,
            },
            &mut eff,
        );
    }

    /// Restores [`ActiveModal::RemoteConnectFailed`] when cancelling `RemoteLogin` entered via `[Edit URL]`.
    pub fn restore_remote_connect_failed(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        let (host_display, summary, detail, retryable, can_edit_url, return_to) =
            self.last_remote_connect_failed.clone().unwrap_or_else(|| {
                (
                    self.remote_host_label
                        .clone()
                        .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string()),
                    t(lang, StrKey::RemoteConnectFailedTitle).to_string(),
                    String::new(),
                    true,
                    self.allow_edit_url_on_fail,
                    self.remote_login_return_on_fail,
                )
            });
        self.replace_active_modal(
            ActiveModal::RemoteConnectFailed {
                host_display,
                summary,
                detail,
                retryable,
                can_edit_url,
                return_to,
            },
            &mut eff,
        );
        eff
    }

    /// Begins switching from remote mode (or a failed remote login) to the local server.
    /// Guards against racing stale remote errors while the GUI boots the local server.
    pub fn begin_switch_to_local(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        self.switching_to_local = true;
        self.allow_edit_url_on_fail = false;
        self.remote_login_return_on_fail = None;
        self.last_remote_stop = None;
        self.last_remote_connect_failed = None;
        self.clear_pending_remember_choice();
        self.clear_remote_login_draft();
        let _ = self.overlays.dismiss_transient_overlays();
        let lang = self.resolved_language();
        self.replace_active_modal(
            ActiveModal::RemoteConnecting {
                host_display: t(lang, StrKey::CommonLocalServer).to_string(),
                stage: RemoteConnectStage::StartingLocal,
                progress_pct: RemoteConnectStage::StartingLocal.default_progress_pct(),
            },
            &mut eff,
        );
        eff.actions.push(ClientAction::Redraw);
        eff
    }

    /// Resets session state for connecting to the local server after `[Switch to Local]` or
    /// `[Logout from Remote Host]`.
    pub fn reset_for_local_fallback(&mut self) {
        self.client_kind = ClientKind::LocalDesktop;
        self.is_remote = false;
        self.remote_host_label = None;
        self.initial_remote_login_completed = true;
        self.switching_to_local = false;
        self.allow_edit_url_on_fail = false;
        self.remote_login_return_on_fail = None;
        self.last_remote_stop = None;
        self.last_remote_connect_failed = None;
        self.clear_pending_remember_choice();
        self.clear_remote_login_draft();
        self.clear_session_transport_state();
        let lang = self.resolved_language();
        if !matches!(
            *self.overlays.modal(),
            ActiveModal::RemoteConnecting {
                stage: RemoteConnectStage::StartingLocal,
                ..
            }
        ) {
            let mut eff = ViewEffects::default();
            self.replace_active_modal(
                ActiveModal::RemoteConnecting {
                    host_display: t(lang, StrKey::CommonLocalServer).to_string(),
                    stage: RemoteConnectStage::StartingLocal,
                    progress_pct: RemoteConnectStage::StartingLocal.default_progress_pct(),
                },
                &mut eff,
            );
        }
        self.mark_dirty();
    }

    /// Resets session state for connecting to a remote host from local mode or after a stop.
    pub fn reset_for_remote_switch(&mut self, host_display: String) {
        self.client_kind = ClientKind::RemoteDesktop;
        self.is_remote = true;
        self.remote_host_label = Some(host_display.clone());
        self.initial_remote_login_completed = false;
        self.switching_to_local = false;
        self.clear_session_transport_state();
        let mut eff = ViewEffects::default();
        self.replace_active_modal(
            ActiveModal::RemoteConnecting {
                host_display,
                stage: RemoteConnectStage::Dialing,
                progress_pct: RemoteConnectStage::Dialing.default_progress_pct(),
            },
            &mut eff,
        );
        self.mark_dirty();
    }

    pub(super) fn clear_session_transport_state(&mut self) {
        self.connected = false;
        self.connection_gen = self.connection_gen.wrapping_add(1).max(1);
        self.client_id = None;
        self.server_version = None;
        self.server_pid = None;
        self.server_os = None;
        self.max_attachment_bytes = None;
        self.closed_tab_count = 0;
        self.last_server_pid = None;
        self.last_server_instance_id = None;
        self.first_snapshot_applied = false;
        self.attached_tab_id = None;
        self.pending_auto_attached_tab_id = None;
        self.last_sent_resize = None;
        self.sync_hold = SyncOutputHold::None;
        self.workspaces.clear();
        self.tabs.clear();
        self.tab_sizes.clear();
        self.viewed_workspace_id = None;
        self.viewed_tab_id = None;
        self.replicas.clear();
        self.background_lru.clear();
        self.remote_listening = None;
        self.remote_host_config = None;
        self.remote_tunnel = RemoteTunnelState::Disabled;
        self.remote_tunnel_logs.clear();
        self.connected_clients = 0;
        self.version_skew_notice = false;
        self.vt_build_mismatch = false;
        self.conpty_fallback = false;
        self.status_message = None;
        self.overlays.reset_for_disconnect();
        self.hovered_url = None;
        self.hovered_url_clickable = false;
        self.url_mouse_down = None;
        self.suppressed_url_mouse_down = false;
        self.clear_pending_attachments();
        let mut withdrawn = Vec::new();
        self.withdraw_all_notification_slots(&mut withdrawn);
        self.pending_actions.extend(withdrawn);
    }

    /// Opens [`ActiveModal::RemoteLogin`], pre-filling either the active failed-login draft
    /// (when `prefill_draft == true`) or the encrypted remembered URL from `remote_login.enc`.
    pub(crate) fn open_remote_login(
        &mut self,
        return_to: RemoteLoginReturn,
        prefill_draft: bool,
    ) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        let _ = self.overlays.dismiss_transient_overlays();

        let (initial_text, remember) = if prefill_draft
            && let Some((draft, rem)) = self.last_remote_login_draft.clone()
        {
            (draft, rem)
        } else {
            eff.runtime_ops
                .push(crate::view_input::RuntimeOp::LoadRememberedRemoteUrl);
            (String::new(), true)
        };

        let url_field = TextFieldState::new(initial_text)
            .with_mask_after_marker("#token=")
            .with_placeholder(t(lang, StrKey::RemoteLoginUrlPlaceholder));
        self.replace_active_modal(
            ActiveModal::RemoteLogin {
                url_field,
                remember,
                error_message: None,
                return_to,
            },
            &mut eff,
        );
        eff
    }

    /// Records the user's in-app remote login submission and opens [`ActiveModal::RemoteConnecting`].
    /// `remote_login.enc` is NOT mutated until the first remote `StateSnapshot` succeeds.
    pub fn set_pending_remote_login(
        &mut self,
        raw_url: String,
        remember: bool,
        return_to: RemoteLoginReturn,
        host_display: String,
    ) -> ViewEffects {
        let mut eff = ViewEffects::default();
        self.clear_remote_login_draft();
        self.clear_pending_remember_choice();
        self.last_remote_login_draft = Some((raw_url.clone(), remember));
        self.pending_remember_choice = Some((remember.then_some(raw_url), remember));
        self.allow_edit_url_on_fail = true;
        self.remote_login_return_on_fail = Some(return_to);
        self.switching_to_local = false;
        self.replace_active_modal(
            ActiveModal::RemoteConnecting {
                host_display,
                stage: RemoteConnectStage::Dialing,
                progress_pct: RemoteConnectStage::Dialing.default_progress_pct(),
            },
            &mut eff,
        );
        eff
    }

    /// Restores [`ActiveModal::RemoteServerStopped`] when cancelling `RemoteLogin` entered from it.
    pub fn restore_remote_server_stopped(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        let (host_display, reason) = self.last_remote_stop.clone().unwrap_or_else(|| {
            (
                self.remote_host_label
                    .clone()
                    .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string()),
                RemoteStopReason::HostStopped,
            )
        });
        self.replace_active_modal(
            ActiveModal::RemoteServerStopped {
                host_display,
                reason,
            },
            &mut eff,
        );
        eff
    }

    /// Resets the modal back to `RemoteConnecting` when clicking `[Retry]` on a retryable failure.
    pub fn begin_remote_retry(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        self.switching_to_local = false;
        if self.pending_remember_choice.is_none()
            && let Some((draft, remember)) = self.last_remote_login_draft.clone()
        {
            self.pending_remember_choice = Some((remember.then_some(draft), remember));
        }
        let lang = self.resolved_language();
        let host_display = self
            .remote_host_label
            .clone()
            .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer).to_string());
        self.replace_active_modal(
            ActiveModal::RemoteConnecting {
                host_display,
                stage: RemoteConnectStage::Dialing,
                progress_pct: RemoteConnectStage::Dialing.default_progress_pct(),
            },
            &mut eff,
        );
        eff
    }

    pub(super) fn commit_pending_remember_choice(&mut self, eff: &mut ViewEffects) {
        let Some((raw_url_opt, remember)) = self.pending_remember_choice.take() else {
            return;
        };
        if remember {
            if let Some(raw_url) = raw_url_opt {
                eff.runtime_ops
                    .push(crate::view_input::RuntimeOp::SaveRememberedRemoteUrl { raw_url });
            }
        } else {
            if let Some(raw_url) = raw_url_opt {
                zeroize_string(raw_url);
            }
            eff.runtime_ops
                .push(crate::view_input::RuntimeOp::ClearRememberedRemoteUrl);
        }
    }

    pub(super) fn clear_pending_remember_choice(&mut self) {
        if let Some((Some(raw_url), _)) = self.pending_remember_choice.take() {
            zeroize_string(raw_url);
        }
    }

    pub(super) fn clear_remote_login_draft(&mut self) {
        if let Some((draft, _)) = self.last_remote_login_draft.take() {
            zeroize_string(draft);
        }
    }

}
