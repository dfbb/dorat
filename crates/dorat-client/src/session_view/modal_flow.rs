use std::collections::HashSet;
use std::time::{Duration, Instant};

use dorat_core::config::{ConfigPatch, order_available_fonts};
use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::icons::normalize_workspace_icon_id;
use dorat_core::keybindings::{KeyCode, KeyMods};
use dorat_core::protocol::{ClientControl, WireFrame};
use dorat_core::security::{SecurityError, parse_remote_host_with_token};
use dorat_core::workspace::{TabId, WorkspaceId, tab_close_guard_info};

use super::commands::CommandRouter;
use super::{
    NEW_TAB_LONG_PRESS_DELAY, ViewEffects, WORKSPACE_COLOR_CYCLE,
    WindowSessionView, default_font_list,
};
use crate::chrome::{HitTarget, PopoverAction, PopoverKind, UiMetrics, max_visible_ssh_hosts};
use crate::modals::{
    ActiveModal, ContextMenuState, FontBrowserTarget, InlineTabRename, ModalAction,
    RemoteLoginReturn, SettingsCategory, SettingsFieldId, SettingsFields, ThemeFilter,
    build_theme_swatches, confirm_quit_remaining_secs,
};
use crate::runtime::ClientAction;
use crate::text_field::{TextFieldKeyResult, TextFieldState};
use crate::view_input::{ConfigCommitPostAction, RuntimeOp, WindowCommand};

impl WindowSessionView {
    /// Begins press-and-hold on top-bar `+`. Returns `true` when entering the 350ms
    /// long-press wait, or `false` if `PopoverKind::SshHosts` was already open and has now closed.
    pub fn begin_new_tab_press_at(&mut self, now: Instant) -> bool {
        let (entered, dirty) = self
            .overlays
            .begin_new_tab_press(now + NEW_TAB_LONG_PRESS_DELAY);
        if dirty {
            self.mark_dirty();
        }
        entered
    }

    /// Updates pointer hover during an active `+` press. Cancels before threshold if pointer
    /// leaves `HitTarget::NewTabButton`; once triggered, tracks hover onto popover items.
    pub fn update_new_tab_press_hover(&mut self, hit: Option<HitTarget>) -> bool {
        if let Some(cancelled) = self
            .overlays
            .cancel_pre_threshold_new_tab_press_if_left(hit.as_ref())
        {
            return cancelled;
        }
        if self.overlays.has_new_tab_press() {
            return self.set_hovered_target(hit);
        }
        false
    }

    /// Cancels any active `+` press state (e.g. on focus loss / capture loss).
    pub fn cancel_new_tab_press(&mut self) -> bool {
        self.overlays.cancel_new_tab_press()
    }

    pub(crate) fn open_ssh_popover(&mut self) {
        self.unfocus_search_bar();
        self.overlays.open_ssh_popover();
        self.mark_dirty();
    }

    fn ssh_popover_max_visible(&self) -> usize {
        let ui = UiMetrics::from_font_size(self.local_config.ui_font_size);
        let anchor_y = self.metrics.height_pt.max(ui.bar_h).max(24.0) + 4.0;
        max_visible_ssh_hosts(self.last_win_size.1, anchor_y, &ui)
    }

    pub fn clamp_ssh_popover_state(&mut self) {
        let host_count = self.effective_ssh_hosts().len();
        let max_vis = self.ssh_popover_max_visible();
        self.overlays.clamp_ssh_popover(host_count, max_vis);
    }

    pub fn move_ssh_popover_selection(&mut self, delta: isize) {
        let host_count = self.effective_ssh_hosts().len();
        let max_vis = self.ssh_popover_max_visible();
        self.overlays
            .move_ssh_popover_selection(delta, host_count, max_vis);
        self.mark_dirty();
    }

    pub fn scroll_ssh_popover(&mut self, delta_rows: isize) -> bool {
        let host_count = self.effective_ssh_hosts().len();
        let max_vis = self.ssh_popover_max_visible();
        if self.overlays.scroll_ssh_popover(delta_rows, host_count, max_vis) {
            self.mark_dirty();
            true
        } else {
            false
        }
    }

    // --- Track 3: Attachment Batch Correlation & Paste Helpers ---


    /// Opens or closes the foreground 64-icon picker modal for `ws_id`.
    pub fn toggle_workspace_icon_picker(&mut self, ws_id: WorkspaceId) {
        let already_open_for_ws = matches!(
            self.overlays.modal(),
            ActiveModal::WorkspaceIconPicker { workspace_id, .. } if workspace_id == &ws_id
        );
        if already_open_for_ws {
            let mut eff = ViewEffects::default();
            self.replace_active_modal(ActiveModal::None, &mut eff);
            self.overlays.set_icon_picker_workspace(None);
        } else {
            let _ = self.open_workspace_icon_picker(ws_id);
        }
    }

    /// Opens the foreground self-drawn 64-icon picker modal for `workspace_id`.
    pub(crate) fn open_workspace_icon_picker(&mut self, workspace_id: WorkspaceId) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let Some(ws) = self.workspaces.iter().find(|w| w.id == workspace_id).cloned() else {
            return eff;
        };
        let workspace_name = ws
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or("(Unnamed)")
            .to_string();
        let _ = self.overlays.dismiss_transient_overlays();
        self.replace_active_modal(
            ActiveModal::WorkspaceIconPicker {
                workspace_id,
                workspace_name,
                current_icon: ws.icon,
                scroll_y: 0.0,
            },
            &mut eff,
        );
        eff
    }

    /// Applies a chosen preset workspace icon, emitting `ClientControl::UpdateWorkspace`
    /// and closing the icon picker modal.
    pub fn select_workspace_icon(&mut self, ws_id: WorkspaceId, icon_id: &str) -> Vec<WireFrame> {
        let normalized = normalize_workspace_icon_id(icon_id);
        let mut outbound = Vec::new();
        if let Ok(frame) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
            workspace_id: ws_id.clone(),
            name: None,
            color: None,
            icon: Some(normalized.to_string()),
        }) {
            outbound.push(frame);
        }
        if let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == ws_id) {
            ws.icon = normalized.to_string();
        }
        self.overlays.set_icon_picker_workspace(None);
        if matches!(*self.overlays.modal(), ActiveModal::WorkspaceIconPicker { .. }) {
            let mut eff = ViewEffects::default();
            self.replace_active_modal(ActiveModal::None, &mut eff);
        } else {
            self.mark_dirty();
        }
        outbound
    }


    /// Unifies modal transitions so overriding or dismissing an open `ThemeBrowser` or
    /// `FontBrowser` always rolls back live preview state before activating `next`.
    pub(crate) fn replace_active_modal(&mut self, next: ActiveModal, eff: &mut ViewEffects) {
        if next.is_open() {
            self.unfocus_search_bar();
        }
        let prev = self.overlays.replace_modal(next);
        match prev {
            ActiveModal::ThemeBrowser { original_theme, .. } => {
                if self.local_config.theme == original_theme {
                    self.restore_local_theme();
                } else {
                    self.preview_theme_spec(&original_theme);
                }
            }
            ActiveModal::FontBrowser { target, .. } => match target {
                FontBrowserTarget::Terminal => {
                    self.font_preview = None;
                    eff.actions.push(ClientAction::SetFontPreview(None));
                }
                FontBrowserTarget::Ui => {
                    self.ui_font_preview = None;
                    eff.actions.push(ClientAction::SetUiFontPreview(None));
                }
            },
            _ => {}
        }
        self.mark_dirty();
    }

    pub(crate) fn open_settings(&mut self) -> ViewEffects {
        if matches!(
            *self.overlays.modal(),
            ActiveModal::RemoteConnecting { .. }
                | ActiveModal::RemoteConnectFailed { .. }
                | ActiveModal::RemoteServerStopped { .. }
                | ActiveModal::RemoteLogin { .. }
        ) {
            return ViewEffects::default();
        }
        self.open_settings_category(SettingsCategory::Appearance)
    }

    pub(crate) fn open_settings_category(&mut self, category: SettingsCategory) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        let _ = self.overlays.dismiss_transient_overlays();
        let effective_cfg = self.effective_config();
        self.replace_active_modal(
            ActiveModal::Settings {
                category,
                scroll_y: 0.0,
                recording_action: None,
                pending_conflict: None,
                fields: Box::new(SettingsFields::from_config_localized(
                    &effective_cfg,
                    lang,
                )),
                confirm_clear_history: false,
                confirm_stop_server: false,
                save_feedback: None,
            },
            &mut eff,
        );
        eff
    }

    pub(crate) fn open_theme_browser(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        let swatches = build_theme_swatches(&self.available_themes, &self.extra_theme_dirs);
        let original = self.local_config.theme.clone();
        self.replace_active_modal(
            ActiveModal::ThemeBrowser {
                search: TextFieldState::new("")
                    .with_placeholder(t(lang, StrKey::ModalThemesSearchPlaceholder)),
                search_focused: false,
                filter: ThemeFilter::All,
                show_more: false,
                scroll_y: 0.0,
                original_theme: original.clone(),
                preview_theme: original,
                swatches,
            },
            &mut eff,
        );
        eff
    }

    pub(crate) fn open_font_browser(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.available_fonts =
            order_available_fonts(std::mem::take(&mut self.available_fonts), &self.local_config.font_family);
        let original = self.local_config.font_family.clone();
        self.replace_active_modal(
            ActiveModal::FontBrowser {
                target: FontBrowserTarget::Terminal,
                search: TextFieldState::new("")
                    .with_placeholder(t(lang, StrKey::ModalFontsSearchPlaceholder)),
                search_focused: false,
                scroll_y: 0.0,
                available_fonts: self.available_fonts.clone(),
                original_font: original.clone(),
                preview_font: original,
            },
            &mut eff,
        );
        eff
    }

    pub(crate) fn open_ui_font_browser(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        let modal_fonts = if self.available_all_fonts.is_empty() {
            default_font_list(&self.local_config.ui_font_family)
        } else {
            self.available_all_fonts = order_available_fonts(
                std::mem::take(&mut self.available_all_fonts),
                &self.local_config.ui_font_family,
            );
            self.available_all_fonts.clone()
        };
        let original = self.local_config.ui_font_family.clone();
        self.replace_active_modal(
            ActiveModal::FontBrowser {
                target: FontBrowserTarget::Ui,
                search: TextFieldState::new("")
                    .with_placeholder(t(lang, StrKey::ModalUiFontsSearchPlaceholder)),
                search_focused: false,
                scroll_y: 0.0,
                available_fonts: modal_fonts,
                original_font: original.clone(),
                preview_font: original,
            },
            &mut eff,
        );
        eff
    }


    pub(crate) fn open_workspace_rename(&mut self, workspace_id: WorkspaceId) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        let current_name = self
            .workspaces
            .iter()
            .find(|w| w.id == workspace_id)
            .and_then(|w| w.name.as_deref())
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let mut field = TextFieldState::new(current_name)
            .with_placeholder(t(lang, StrKey::ModalRenameWorkspacePlaceholder));
        field.select_all();
        let _ = self.overlays.dismiss_transient_overlays();
        self.replace_active_modal(
            ActiveModal::WorkspaceRename {
                workspace_id,
                field,
            },
            &mut eff,
        );
        eff
    }

    /// Checks `ws.tab_ids.is_empty()`: non-empty opens `Notice`; empty opens `ConfirmDeleteWorkspace`.
    pub(crate) fn open_delete_workspace_prompt(&mut self, workspace_id: WorkspaceId) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        let Some(ws) = self.workspaces.iter().find(|w| w.id == workspace_id).cloned() else {
            return eff;
        };
        let ws_name = ws
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| t(lang, StrKey::CommonUnnamed))
            .to_string();
        let _ = self.overlays.dismiss_transient_overlays();

        let next = if !ws.tab_ids.is_empty() {
            let count_str = ws.tab_ids.len().to_string();
            ActiveModal::Notice {
                title: t(lang, StrKey::ModalCannotDeleteWorkspaceTitle).to_string(),
                message: tf(
                    lang,
                    StrKey::ModalCannotDeleteWorkspaceBody,
                    &[("name", ws_name.as_str()), ("count", count_str.as_str())],
                ),
            }
        } else {
            ActiveModal::ConfirmDeleteWorkspace {
                workspace_id,
                workspace_name: ws_name,
            }
        };
        self.replace_active_modal(next, &mut eff);
        eff
    }

    /// Opens the 5-second quit confirmation dialog for local sessions (defaulting to keeping
    /// the background server running). Remote sessions quit immediately without prompting
    /// and never stop the remote server.
    pub(crate) fn open_quit_confirm_at(&mut self, now: Instant) -> ViewEffects {
        let mut eff = ViewEffects::default();
        if self.is_remote {
            if matches!(
                *self.overlays.modal(),
                ActiveModal::RemoteConnecting { .. }
                    | ActiveModal::RemoteConnectFailed { .. }
                    | ActiveModal::RemoteServerStopped { .. }
                    | ActiveModal::RemoteLogin { .. }
            ) {
                self.replace_active_modal(ActiveModal::None, &mut eff);
            }
            self.clear_pending_remember_choice();
            self.clear_remote_login_draft();
            eff.actions.push(ClientAction::QuitGuiOnly);
            return eff;
        }
        if matches!(*self.overlays.modal(), ActiveModal::ConfirmQuit { .. }) {
            return eff;
        }
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.replace_active_modal(
            ActiveModal::ConfirmQuit {
                deadline: now + Duration::from_secs(5),
                remaining_secs: 5,
            },
            &mut eff,
        );
        eff
    }

    /// Advances active modal timers (5-second quit countdown) and `+` long-press threshold
    /// against `now`. Idempotent when called multiple times at the same `now`.
    pub fn tick_modal_timers_at(&mut self, now: Instant) -> ViewEffects {
        let mut eff = ViewEffects::default();
        if let Some(ActiveModal::ConfirmQuit {
            deadline,
            remaining_secs,
        }) = self.overlays.open_modal_mut()
        {
            let rem = confirm_quit_remaining_secs(*deadline, now);
            if rem == 0 {
                self.replace_active_modal(ActiveModal::None, &mut eff);
                eff.actions.push(ClientAction::QuitGuiOnly);
            } else if rem != *remaining_secs {
                *remaining_secs = rem;
                self.mark_dirty();
            }
        }
        if self.overlays.poll_new_tab_long_press(now) {
            self.unfocus_search_bar();
            self.mark_dirty();
            eff.actions.push(ClientAction::Redraw);
        }
        if let Some(toast) = &self.reload_toast
            && now >= toast.deadline
        {
            self.reload_toast = None;
            self.mark_dirty();
            eff.actions.push(ClientAction::Redraw);
        }
        if let Some(deadline) = self
            .viewed_tab_id
            .as_deref()
            .and_then(|id| self.replicas.get(id))
            .and_then(|r| r.overlay.search.dirty_after)
            && now >= deadline
        {
            self.run_search_now(true);
            eff.actions.push(ClientAction::Redraw);
        }
        eff
    }

    pub(crate) fn open_quit_stop_server_confirm(&mut self) -> ViewEffects {
        let mut eff = ViewEffects::default();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        let _ = self.overlays.take_inline_rename();
        self.replace_active_modal(ActiveModal::ConfirmQuitStopServer, &mut eff);
        eff
    }

    pub fn record_pending_new_tab(&mut self, ws_id: &str) {
        if let Some(ws) = self.workspaces.iter().find(|w| w.id == ws_id) {
            let existing: HashSet<TabId> = ws.tab_ids.iter().cloned().collect();
            self.pending_new_tab = Some((ws_id.to_string(), existing));
        } else {
            self.pending_new_tab = None;
        }
    }

    pub fn open_tab_context_menu(&mut self, tab_id: &str, x: f32, y: f32) -> bool {
        if self.overlays.modal().is_open() {
            return false;
        }
        let Some(tab) = self.tabs.get(tab_id) else {
            return false;
        };
        let source_ws_id = tab.workspace_id.clone();
        self.unfocus_search_bar();
        self.hovered_target = None;
        self.overlays.open_context_menu(ContextMenuState::tab(
            x,
            y,
            tab_id.to_string(),
            source_ws_id,
        ));
        self.mark_dirty();
        true
    }

    pub fn begin_inline_tab_rename(&mut self, tab_id: &str) -> bool {
        let Some(tab) = self.tabs.get(tab_id) else {
            return false;
        };
        let lang = self.resolved_language();
        let initial = tab.display_title().to_string();
        let mut field = TextFieldState::new(initial)
            .with_placeholder(t(lang, StrKey::ModalTabTitlePlaceholder));
        field.select_all();
        self.overlays.set_popover(PopoverKind::None);
        let _ = self.overlays.take_context_menu();
        self.unfocus_search_bar();
        self.exit_selection_mode(false);
        self.overlays.open_inline_rename(InlineTabRename {
            tab_id: tab_id.to_string(),
            field,
        });
        self.mark_dirty();
        true
    }


    /// Scrolls the active modal's `ScrollPanel` when a modal is open (`delta_y_pt > 0` scrolls down),
    /// or dismisses an open context menu before scroll events can reach the background terminal.
    /// Returns `true` whenever a modal or context menu intercepts the scroll event.
    pub fn handle_modal_scroll(&mut self, x_pt: f32, y_pt: f32, delta_y_pt: f32) -> bool {
        if self.overlays.context_menu().is_some() {
            let (platform, win_w, win_h) = self.chrome_layout_size();
            let sub_scroll = self
                .ensure_chrome_layout(platform, win_w, win_h)
                .context_menu
                .as_ref()
                .and_then(|layout| {
                    let max_s = layout.max_submenu_scroll();
                    if max_s > 0.5 && layout.submenu_rect.is_some_and(|r| r.contains(x_pt, y_pt)) {
                        Some(max_s)
                    } else {
                        None
                    }
                });
            if let Some(max_s) = sub_scroll {
                if self.overlays.scroll_context_menu_submenu(delta_y_pt, max_s) {
                    self.mark_dirty();
                }
                return true;
            }
            let _ = self.overlays.take_context_menu();
            self.mark_dirty();
            return true;
        }
        if !self.overlays.modal().is_open() {
            if self.overlays.popover() == PopoverKind::SshHosts {
                let (platform, win_w, win_h) = self.chrome_layout_size();
                if let Some(pop) = self
                    .ensure_chrome_layout(platform, win_w, win_h)
                    .popover
                    .as_ref()
                    && pop.rect.contains(x_pt, y_pt)
                {
                    if delta_y_pt.is_finite() && delta_y_pt != 0.0 {
                        let step = if delta_y_pt > 0.0 { 1 } else { -1 };
                        let _ = self.scroll_ssh_popover(step);
                    }
                    return true;
                }
            }
            return false;
        }
        if !delta_y_pt.is_finite() || delta_y_pt == 0.0 {
            return true;
        }

        let (platform, win_w, win_h) = self.chrome_layout_size();
        let Some((max_scroll, in_rect)) = self
            .ensure_chrome_layout(platform, win_w, win_h)
            .modal
            .as_ref()
            .map(|l| (l.max_scroll(), l.modal_rect.contains(x_pt, y_pt)))
        else {
            return true;
        };
        if max_scroll <= 0.0 || !in_rect {
            return true;
        }

        let changed = match self.overlays.open_modal_mut() {
            Some(
                ActiveModal::Settings { scroll_y, .. }
                | ActiveModal::CommandPalette { scroll_y, .. }
                | ActiveModal::ThemeBrowser { scroll_y, .. }
                | ActiveModal::FontBrowser { scroll_y, .. }
                | ActiveModal::WorkspaceIconPicker { scroll_y, .. },
            ) => {
                let next = (*scroll_y + delta_y_pt).clamp(0.0, max_scroll);
                if (next - *scroll_y).abs() > 0.01 {
                    *scroll_y = next;
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if changed {
            self.mark_dirty();
        }
        true
    }


    pub(super) fn dismiss_modal_if_allowed(&mut self, allow_dangerous_cancel: bool, eff: &mut ViewEffects) {
        match self.overlays.modal() {
            ActiveModal::None
            | ActiveModal::RemoteConnecting { .. }
            | ActiveModal::RemoteConnectFailed { .. }
            | ActiveModal::RemoteServerStopped { .. }
            | ActiveModal::RemoteLogin { .. } => return,
            ActiveModal::Settings { .. }
            | ActiveModal::ThemeBrowser { .. }
            | ActiveModal::FontBrowser { .. }
            | ActiveModal::ConfirmDeleteWorkspace { .. }
            | ActiveModal::ConfirmCloseTab { .. }
            | ActiveModal::ConfirmCloseOtherTabs { .. }
            | ActiveModal::ConfirmQuit { .. }
            | ActiveModal::ConfirmQuitStopServer
                if !allow_dangerous_cancel =>
            {
                return;
            }
            _ => {}
        }
        self.replace_active_modal(ActiveModal::None, eff);
    }

    pub(super) fn request_close_tab(&mut self, tab_id: TabId, eff: &mut ViewEffects) {
        if let Some(meta) = self.tabs.get(&tab_id)
            && let Some(guard) = tab_close_guard_info(meta, self.local_config.confirm_close_tab)
        {
            let tab_title = meta.display_title().to_string();
            self.replace_active_modal(
                ActiveModal::ConfirmCloseTab {
                    tab_id,
                    tab_title,
                    guard,
                },
                eff,
            );
            return;
        }
        if let Ok(f) = WireFrame::client_control(&ClientControl::CloseTab { tab_id }) {
            eff.outbound.push(f);
        }
    }


    pub(super) fn handle_modal_key(
        &mut self,
        mods: KeyMods,
        key: KeyCode,
        is_macos: bool,
        now: Instant,
        eff: &mut ViewEffects,
    ) {
        let is_remote = self.is_remote;
        if key == KeyCode::Tab
            && let Some(ActiveModal::Settings {
                category, fields, ..
            }) = self.overlays.open_modal_mut()
        {
            fields.cycle_focus(*category, is_remote);
            self.mark_dirty();
            return;
        }

        if let Some(field) = self
            .overlays
            .open_modal_mut()
            .and_then(ActiveModal::focused_text_field_mut)
        {
            match field.handle_key(mods, key, is_macos) {
                TextFieldKeyResult::Handled => {
                    self.mark_dirty();
                    return;
                }
                TextFieldKeyResult::Copy(text) => {
                    eff.actions.push(ClientAction::CopyClipboard(text));
                    self.mark_dirty();
                    return;
                }
                TextFieldKeyResult::Cancel => {
                    if matches!(*self.overlays.modal(), ActiveModal::RemoteLogin { .. }) {
                        self.apply_modal_action(ModalAction::CancelRemoteLogin, now, eff);
                    } else {
                        self.dismiss_modal_if_allowed(true, eff);
                    }
                    return;
                }
                TextFieldKeyResult::Submit => {
                    match self.overlays.modal() {
                        ActiveModal::WorkspaceRename { .. } => {
                            self.apply_modal_action(ModalAction::WorkspaceRenameConfirm, now, eff);
                        }
                        ActiveModal::Settings { fields, .. }
                            if matches!(
                                fields.focused,
                                Some(
                                    SettingsFieldId::SshHostTitle | SettingsFieldId::SshHostCommand
                                )
                            ) =>
                        {
                            self.save_ssh_host_from_modal(eff);
                        }
                        ActiveModal::Settings { .. } => {
                            self.commit_settings_fields(eff);
                        }
                        ActiveModal::ThemeBrowser { .. } => {
                            self.apply_modal_action(ModalAction::ThemeBrowserConfirm, now, eff);
                        }
                        ActiveModal::FontBrowser { .. } => {
                            self.apply_modal_action(ModalAction::FontBrowserConfirm, now, eff);
                        }
                        ActiveModal::RemoteLogin { .. } => {
                            self.apply_modal_action(ModalAction::SubmitRemoteLogin, now, eff);
                        }
                        _ => {}
                    }
                    return;
                }
                TextFieldKeyResult::RequestPaste | TextFieldKeyResult::Ignored => {
                    return;
                }
            }
        }

        match key {
            KeyCode::Escape => match self.overlays.modal() {
                ActiveModal::RemoteLogin { .. } => {
                    self.apply_modal_action(ModalAction::CancelRemoteLogin, now, eff);
                }
                ActiveModal::RemoteConnectFailed { .. } => {
                    self.apply_modal_action(ModalAction::QuitFromRemoteModal, now, eff);
                }
                ActiveModal::RemoteConnecting { .. } | ActiveModal::RemoteServerStopped { .. } => {}
                _ => {
                    self.dismiss_modal_if_allowed(true, eff);
                }
            },
            KeyCode::Enter => {
                let act = match self.overlays.modal() {
                    ActiveModal::Notice { .. } => Some(ModalAction::DismissNotice),
                    ActiveModal::ConfirmDeleteWorkspace { workspace_id, .. } => {
                        Some(ModalAction::DeleteWorkspaceConfirm(workspace_id.clone()))
                    }
                    ActiveModal::ConfirmCloseTab { tab_id, .. } => {
                        Some(ModalAction::CloseTabConfirm(tab_id.clone()))
                    }
                    ActiveModal::ConfirmCloseOtherTabs { .. } => {
                        Some(ModalAction::CloseOtherTabsConfirm)
                    }
                    ActiveModal::ConfirmQuit { .. } => Some(ModalAction::QuitKeepServerConfirm),
                    ActiveModal::ConfirmQuitStopServer => Some(ModalAction::QuitStopServerConfirm),
                    ActiveModal::ThemeBrowser { .. } => Some(ModalAction::ThemeBrowserConfirm),
                    ActiveModal::FontBrowser { .. } => Some(ModalAction::FontBrowserConfirm),
                    ActiveModal::RemoteConnectFailed { .. }
                    | ActiveModal::RemoteServerStopped { .. } => Some(ModalAction::SwitchToLocal),
                    ActiveModal::RemoteLogin { .. } => Some(ModalAction::SubmitRemoteLogin),
                    _ => None,
                };
                if let Some(a) = act {
                    self.apply_modal_action(a, now, eff);
                }
            }
            KeyCode::ArrowDown | KeyCode::PageDown => {
                let step = if key == KeyCode::PageDown { 120.0 } else { 32.0 };
                let (cx, cy) = self.modal_scroll_center_pt();
                let _ = self.handle_modal_scroll(cx, cy, step);
            }
            KeyCode::ArrowUp | KeyCode::PageUp => {
                let step = if key == KeyCode::PageUp { -120.0 } else { -32.0 };
                let (cx, cy) = self.modal_scroll_center_pt();
                let _ = self.handle_modal_scroll(cx, cy, step);
            }
            _ => {}
        }
    }

    pub(super) fn apply_modal_action(&mut self, action: ModalAction, now: Instant, eff: &mut ViewEffects) {
        if crate::settings_panes::dispatch_settings_action(self, &action, now, eff) {
            return;
        }
        match action {
            ModalAction::Close | ModalAction::DismissNotice => {
                self.dismiss_modal_if_allowed(true, eff);
            }
            ModalAction::SelectSettingsCategory(cat) => {
                let mut switched_to_remote = false;
                if let Some(ActiveModal::Settings {
                    category,
                    scroll_y,
                    recording_action,
                    pending_conflict,
                    fields,
                    confirm_clear_history,
                    confirm_stop_server,
                    ..
                }) = self.overlays.open_modal_mut()
                {
                    *category = cat;
                    *scroll_y = 0.0;
                    *recording_action = None;
                    *pending_conflict = None;
                    fields.focused = None;
                    *confirm_clear_history = false;
                    *confirm_stop_server = false;
                    switched_to_remote = cat == SettingsCategory::Remote;
                    self.mark_dirty();
                }
                if switched_to_remote
                    && !self.is_remote
                    && let Ok(f) = WireFrame::client_control(&ClientControl::QueryServerStatus)
                {
                    eff.outbound.push(f);
                }
            }
            ModalAction::FocusSettingsField(id) => {
                if let Some(ActiveModal::Settings {
                    fields,
                    recording_action,
                    ..
                }) = self.overlays.open_modal_mut()
                {
                    *recording_action = None;
                    fields.focused = Some(id);
                    self.mark_dirty();
                }
            }
            ModalAction::SaveSettings => {
                self.commit_settings_fields(eff);
            }
            ModalAction::LogoutFromRemoteHost | ModalAction::SwitchToLocal => {
                eff.runtime_ops.push(RuntimeOp::CancelRemote);
                eff.merge(self.begin_switch_to_local());
                eff.actions.push(ClientAction::SwitchToLocalMode);
            }
            ModalAction::QuitFromRemoteModal => {
                self.replace_active_modal(ActiveModal::None, eff);
                eff.actions.push(ClientAction::QuitGuiOnly);
            }
            ModalAction::RetryRemoteConnect => {
                eff.merge(self.begin_remote_retry());
                eff.runtime_ops.push(RuntimeOp::RetryRemote);
            }
            ModalAction::EditRemoteLoginUrl => {
                eff.merge(self.open_remote_login(RemoteLoginReturn::ConnectFailed, true));
            }
            ModalAction::OpenRemoteLoginFromStopped => {
                eff.merge(self.open_remote_login(RemoteLoginReturn::RemoteServerStopped, false));
            }
            ModalAction::RemoteLoginFocusUrl => {
                self.mark_dirty();
            }
            ModalAction::ToggleRemoteLoginReveal => {
                if let Some(ActiveModal::RemoteLogin { url_field, .. }) = self.overlays.open_modal_mut() {
                    url_field.toggle_reveal();
                    self.mark_dirty();
                }
            }
            ModalAction::ToggleRememberRemoteLogin => {
                if let Some(ActiveModal::RemoteLogin { remember, .. }) = self.overlays.open_modal_mut() {
                    *remember = !*remember;
                    self.mark_dirty();
                }
            }
            ModalAction::CancelRemoteLogin => {
                let return_to = match self.overlays.modal() {
                    ActiveModal::RemoteLogin { return_to, .. } => Some(*return_to),
                    _ => None,
                };
                match return_to {
                    Some(RemoteLoginReturn::SettingsRemote) => {
                        eff.merge(self.open_settings_category(SettingsCategory::Remote));
                    }
                    Some(RemoteLoginReturn::RemoteServerStopped) => {
                        eff.merge(self.restore_remote_server_stopped());
                    }
                    Some(RemoteLoginReturn::ConnectFailed) => {
                        eff.merge(self.restore_remote_connect_failed());
                    }
                    None => {}
                }
            }
            ModalAction::SubmitRemoteLogin => {
                let lang = self.resolved_language();
                let submitted = if let Some(ActiveModal::RemoteLogin {
                    url_field,
                    remember,
                    error_message,
                    return_to,
                }) = self.overlays.open_modal_mut()
                {
                    let raw = url_field.text.trim().to_string();
                    if raw.is_empty() {
                        *error_message = Some(t(lang, StrKey::RemoteLoginErrEmpty).to_string());
                        self.mark_dirty();
                        None
                    } else {
                        match parse_remote_host_with_token(&raw, false) {
                            Ok((url, Some(password))) if !password.is_empty() => {
                                *error_message = None;
                                Some((raw, url, password, *remember, *return_to))
                            }
                            Ok((_, _)) => {
                                *error_message =
                                    Some(t(lang, StrKey::RemoteLoginErrMissingToken).to_string());
                                self.mark_dirty();
                                None
                            }
                            Err(SecurityError::InsecureNonLoopbackHttp { .. }) => {
                                *error_message =
                                    Some(t(lang, StrKey::RemoteLoginErrInsecureHttp).to_string());
                                self.mark_dirty();
                                None
                            }
                            Err(err) => {
                                let detail = err.to_string();
                                *error_message = Some(tf(
                                    lang,
                                    StrKey::RemoteLoginErrInvalidUrl,
                                    &[("detail", detail.as_str())],
                                ));
                                self.mark_dirty();
                                None
                            }
                        }
                    }
                } else {
                    None
                };

                if let Some((raw_url, url, password, remember, return_to)) = submitted {
                    let host_display = url.display_host();
                    eff.merge(self.set_pending_remote_login(
                        raw_url,
                        remember,
                        return_to,
                        host_display,
                    ));
                    eff.actions
                        .push(ClientAction::SwitchToRemoteMode { url, password });
                }
            }
            ModalAction::ThemeBrowserFocusSearch => {
                if let Some(ActiveModal::ThemeBrowser { search_focused, .. }) = self.overlays.open_modal_mut() {
                    *search_focused = true;
                    self.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserSetFilter(f) => {
                if let Some(ActiveModal::ThemeBrowser {
                    filter, scroll_y, ..
                }) = self.overlays.open_modal_mut()
                {
                    *filter = f;
                    *scroll_y = 0.0;
                    self.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserShowMore => {
                if let Some(ActiveModal::ThemeBrowser { show_more, .. }) = self.overlays.open_modal_mut() {
                    *show_more = true;
                    self.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserSelectPreview(name) => {
                let spec_opt = if let Some(ActiveModal::ThemeBrowser {
                    preview_theme,
                    search_focused,
                    ..
                }) = self.overlays.open_modal_mut()
                {
                    *search_focused = false;
                    let chosen = name.trim().to_string();
                    *preview_theme = chosen.clone();
                    Some(chosen)
                } else {
                    None
                };
                if let Some(spec) = spec_opt {
                    self.preview_theme_spec(&spec);
                }
            }
            ModalAction::ThemeBrowserConfirm => {
                let chosen = if let ActiveModal::ThemeBrowser { preview_theme, .. } = self.overlays.modal() {
                    Some(preview_theme.clone())
                } else {
                    None
                };
                let _ = self.overlays.replace_modal(ActiveModal::None);
                if let Some(spec) = chosen {
                    self.prepare_config_commit(
                        &[ConfigPatch::Theme(spec)],
                        ConfigCommitPostAction::None,
                        eff,
                    );
                } else {
                    self.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserCancel => {
                self.dismiss_modal_if_allowed(true, eff);
            }
            ModalAction::FontBrowserFocusSearch => {
                if let Some(ActiveModal::FontBrowser { search_focused, .. }) = self.overlays.open_modal_mut() {
                    *search_focused = true;
                    self.mark_dirty();
                }
            }
            ModalAction::FontBrowserSelectPreview(font_name) => {
                let target_opt = if let Some(ActiveModal::FontBrowser {
                    target,
                    preview_font,
                    search_focused,
                    ..
                }) = self.overlays.open_modal_mut()
                {
                    *search_focused = false;
                    *preview_font = font_name.clone();
                    Some(*target)
                } else {
                    None
                };
                match target_opt {
                    Some(FontBrowserTarget::Terminal) => {
                        self.font_preview = Some(font_name.clone());
                        self.mark_dirty();
                        eff.actions
                            .push(ClientAction::SetFontPreview(Some(font_name)));
                    }
                    Some(FontBrowserTarget::Ui) => {
                        self.ui_font_preview = Some(font_name.clone());
                        self.mark_dirty();
                        eff.actions
                            .push(ClientAction::SetUiFontPreview(Some(font_name)));
                    }
                    None => {}
                }
            }
            ModalAction::FontBrowserConfirm => {
                let chosen = if let ActiveModal::FontBrowser {
                    target,
                    preview_font,
                    ..
                } = self.overlays.modal()
                {
                    Some((*target, preview_font.clone()))
                } else {
                    None
                };
                let _ = self.overlays.replace_modal(ActiveModal::None);
                match chosen {
                    Some((FontBrowserTarget::Terminal, font)) => {
                        self.font_preview = None;
                        eff.actions.push(ClientAction::SetFontPreview(None));
                        self.prepare_config_commit(
                            &[ConfigPatch::FontFamily(font)],
                            ConfigCommitPostAction::None,
                            eff,
                        );
                    }
                    Some((FontBrowserTarget::Ui, font)) => {
                        self.ui_font_preview = None;
                        eff.actions.push(ClientAction::SetUiFontPreview(None));
                        self.prepare_config_commit(
                            &[ConfigPatch::UiFontFamily(font)],
                            ConfigCommitPostAction::None,
                            eff,
                        );
                    }
                    None => {
                        self.mark_dirty();
                    }
                }
            }
            ModalAction::FontBrowserCancel => {
                self.dismiss_modal_if_allowed(true, eff);
            }
            ModalAction::WorkspaceRenameFocusField => {}
            ModalAction::WorkspaceRenameConfirm => {
                let submitted = if let ActiveModal::WorkspaceRename {
                    workspace_id,
                    field,
                } = self.overlays.modal()
                {
                    let trimmed = field.text.trim();
                    let name = (!trimmed.is_empty()).then(|| trimmed.to_string());
                    Some((workspace_id.clone(), name))
                } else {
                    None
                };
                self.replace_active_modal(ActiveModal::None, eff);
                if let Some((workspace_id, name)) = submitted
                    && let Ok(f) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
                        workspace_id,
                        name: Some(name),
                        color: None,
                        icon: None,
                    })
                {
                    eff.outbound.push(f);
                }
            }
            ModalAction::WorkspaceRenameCancel => {
                self.replace_active_modal(ActiveModal::None, eff);
            }
            ModalAction::WorkspaceIconPickerSelect(ws_id, icon_id) => {
                eff.outbound
                    .extend(self.select_workspace_icon(ws_id, &icon_id));
            }
            ModalAction::WorkspaceIconPickerCancel => {
                self.replace_active_modal(ActiveModal::None, eff);
            }
            ModalAction::DeleteWorkspaceConfirm(ws_id) => {
                self.replace_active_modal(ActiveModal::None, eff);
                if let Ok(f) =
                    WireFrame::client_control(&ClientControl::DeleteWorkspace { workspace_id: ws_id })
                {
                    eff.outbound.push(f);
                }
            }
            ModalAction::DeleteWorkspaceCancel => {
                self.replace_active_modal(ActiveModal::None, eff);
            }
            ModalAction::QuitKeepServerConfirm => {
                self.replace_active_modal(ActiveModal::None, eff);
                eff.actions.push(ClientAction::QuitGuiOnly);
            }
            ModalAction::QuitAndStopServerConfirm => {
                self.replace_active_modal(ActiveModal::None, eff);
                if self.is_remote {
                    eff.actions.push(ClientAction::QuitGuiOnly);
                } else {
                    eff.runtime_ops.push(RuntimeOp::ShutdownServer);
                }
            }
            ModalAction::QuitCancel => {
                self.replace_active_modal(ActiveModal::None, eff);
            }
            ModalAction::QuitStopServerConfirm => {
                self.replace_active_modal(ActiveModal::None, eff);
                if !self.is_remote {
                    eff.runtime_ops.push(RuntimeOp::ShutdownServer);
                }
            }
            ModalAction::QuitStopServerCancel => {
                self.replace_active_modal(ActiveModal::None, eff);
            }
            ModalAction::CloseTabConfirm(tab_id) => {
                self.replace_active_modal(ActiveModal::None, eff);
                if let Ok(f) = WireFrame::client_control(&ClientControl::CloseTab { tab_id }) {
                    eff.outbound.push(f);
                }
                self.mark_dirty();
            }
            ModalAction::CloseTabCancel | ModalAction::CloseOtherTabsCancel => {
                self.replace_active_modal(ActiveModal::None, eff);
            }
            ModalAction::CommandPaletteFocusField => {}
            ModalAction::CommandPaletteClose => {
                self.replace_active_modal(ActiveModal::None, eff);
            }
            ModalAction::CommandPaletteExecute(act) => {
                // Close Command Palette BEFORE dispatching the chosen action.
                self.replace_active_modal(ActiveModal::None, eff);
                if let Some(cmd) = CommandRouter::from_key_action(act) {
                    eff.merge(self.execute_at(cmd, now));
                }
            }
            ModalAction::CloseOtherTabsConfirm => {
                let tab_ids = match self.overlays.modal() {
                    ActiveModal::ConfirmCloseOtherTabs { tab_ids } => tab_ids.clone(),
                    _ => Vec::new(),
                };
                self.replace_active_modal(ActiveModal::None, eff);
                for tab_id in tab_ids {
                    if let Ok(f) = WireFrame::client_control(&ClientControl::CloseTab { tab_id }) {
                        eff.outbound.push(f);
                    }
                }
                self.mark_dirty();
            }
            _ => {}
        }
    }

    pub(super) fn apply_popover_action(
        &mut self,
        action: PopoverAction,
        now: Instant,
        eff: &mut ViewEffects,
    ) {
        if let Some(cmd) = CommandRouter::from_popover_action(&action) {
            eff.merge(self.execute_at(cmd, now));
            return;
        }
        match action {
            PopoverAction::RenameWorkspace(ws_id) => {
                eff.merge(self.open_workspace_rename(ws_id));
            }
            PopoverAction::CycleWorkspaceColor(ws_id) => {
                if let Some(ws) = self.workspaces.iter().find(|w| w.id == ws_id) {
                    let cur_idx = WORKSPACE_COLOR_CYCLE
                        .iter()
                        .position(|c| c.eq_ignore_ascii_case(&ws.color))
                        .unwrap_or(0);
                    let next_color =
                        WORKSPACE_COLOR_CYCLE[(cur_idx + 1) % WORKSPACE_COLOR_CYCLE.len()];
                    if let Ok(f) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
                        workspace_id: ws_id,
                        name: None,
                        color: Some(next_color.to_string()),
                        icon: None,
                    }) {
                        eff.outbound.push(f);
                    }
                    self.mark_dirty();
                }
            }
            PopoverAction::ToggleWorkspaceIconPicker(ws_id) => {
                eff.merge(self.open_workspace_icon_picker(ws_id));
            }
            PopoverAction::SelectWorkspaceIcon(ws_id, icon_id) => {
                eff.outbound
                    .extend(self.select_workspace_icon(ws_id, &icon_id));
            }
            PopoverAction::DeleteWorkspaceRequest(ws_id) => {
                eff.merge(self.open_delete_workspace_prompt(ws_id));
            }
            PopoverAction::DeleteWorkspaceConfirm(ws_id) => {
                self.overlays.set_popover(PopoverKind::None);
                if let Ok(f) =
                    WireFrame::client_control(&ClientControl::DeleteWorkspace { workspace_id: ws_id })
                {
                    eff.outbound.push(f);
                }
                self.mark_dirty();
            }
            PopoverAction::DeleteWorkspaceCancel => {
                self.overlays.set_pending_delete_workspace(None);
                self.mark_dirty();
            }
            PopoverAction::StopServerRequest => {
                if !self.is_remote {
                    self.overlays.set_pending_stop_server_confirm(true);
                    self.mark_dirty();
                }
            }
            PopoverAction::StopServerCancel => {
                self.overlays.set_pending_stop_server_confirm(false);
                self.mark_dirty();
            }
            PopoverAction::ConnectSshHost(idx) => {
                self.overlays.close_ssh_popover();
                if let Some(host) = self.effective_ssh_hosts().get(idx).cloned() {
                    eff.merge(self.execute_at(
                        WindowCommand::NewTab {
                            source_tab_id: None,
                            custom_title: Some(host.title),
                            initial_command: Some(host.command),
                        },
                        now,
                    ));
                }
                self.mark_dirty();
            }
            _ => {}
        }
    }

}
