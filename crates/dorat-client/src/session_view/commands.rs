use std::time::Instant;

use dorat_core::config::{
    ConfigPatch, DEFAULT_FONT_SIZE, DEFAULT_UI_FONT_SIZE, MAX_FONT_SIZE, MAX_OPACITY,
    MAX_UI_FONT_SIZE, MIN_FONT_SIZE, MIN_OPACITY, MIN_UI_FONT_SIZE,
};
use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::icons::pick_random_workspace_icon_id;
use dorat_core::keybindings::{KeyActionId, KeyCode, KeyMods};
use dorat_core::protocol::{ClientControl, WireFrame};
use dorat_core::security::{MIN_REMOTE_PASSWORD_LEN, generate_remote_password};
use dorat_core::workspace::TabId;

use super::config_apply::set_settings_notice;
use super::{ViewEffects, WORKSPACE_COLOR_CYCLE, WindowSessionView};
use crate::chrome::{HitTarget, PopoverAction, PopoverKind};
use crate::content_processor::build_search_url;
use crate::modals::{
    ActiveModal, ContextMenuAction, ContextMenuKind, ContextMenuState, SettingsCategory,
};
use crate::runtime::ClientAction;
use crate::text_field::TextFieldState;
use crate::view_input::{ConfigCommitPostAction, RuntimeOp, WindowCommand};

pub(super) struct CommandRouter;

impl CommandRouter {
    pub(super) fn from_key_action(action: KeyActionId) -> Option<WindowCommand> {
        match action {
            KeyActionId::QuitGui => Some(WindowCommand::QuitGui),
            KeyActionId::QuitStopServer => Some(WindowCommand::QuitStopServer),
            KeyActionId::NewWindow => Some(WindowCommand::NewWindow),
            KeyActionId::CloseWindow => Some(WindowCommand::CloseWindow),
            KeyActionId::NextWindow => Some(WindowCommand::NextWindow),
            KeyActionId::MinimizeWindow => Some(WindowCommand::MinimizeWindow),
            KeyActionId::ToggleFullscreen => Some(WindowCommand::ToggleFullscreen),
            KeyActionId::NewTab => Some(WindowCommand::NewTab {
                source_tab_id: None,
                custom_title: None,
                initial_command: None,
            }),
            KeyActionId::CloseTab => Some(WindowCommand::CloseTab(None)),
            KeyActionId::ReopenClosedTab => Some(WindowCommand::ReopenClosedTab),
            KeyActionId::PrevTab => Some(WindowCommand::PrevTab),
            KeyActionId::NextTab => Some(WindowCommand::NextTab),
            KeyActionId::MoveTabLeft => Some(WindowCommand::MoveTabLeft),
            KeyActionId::MoveTabRight => Some(WindowCommand::MoveTabRight),
            KeyActionId::CloseOtherTabs => Some(WindowCommand::CloseOtherTabs),
            KeyActionId::OpenSshMenu => Some(WindowCommand::ToggleSshPopover),
            KeyActionId::OpenSettings => Some(WindowCommand::OpenSettings(None)),
            KeyActionId::ToggleWorkspace => Some(WindowCommand::ToggleWorkspacePopover),
            KeyActionId::Copy => Some(WindowCommand::CopySelection),
            KeyActionId::Paste => Some(WindowCommand::Paste),
            KeyActionId::PasteEscaped => Some(WindowCommand::PasteEscaped),
            KeyActionId::FontSizeIncrease => Some(WindowCommand::FontSizeIncrease),
            KeyActionId::FontSizeDecrease => Some(WindowCommand::FontSizeDecrease),
            KeyActionId::FontSizeReset => Some(WindowCommand::FontSizeReset),
            KeyActionId::ScrollLineUp => Some(WindowCommand::ScrollLineUp),
            KeyActionId::ScrollLineDown => Some(WindowCommand::ScrollLineDown),
            KeyActionId::ScrollPageUp => Some(WindowCommand::ScrollPageUp),
            KeyActionId::ScrollPageDown => Some(WindowCommand::ScrollPageDown),
            KeyActionId::ScrollToTop => Some(WindowCommand::ScrollToTop),
            KeyActionId::ScrollToBottom => Some(WindowCommand::ScrollToBottom),
            KeyActionId::ClearScrollback => Some(WindowCommand::ClearScrollback),
            KeyActionId::SoftResetTerminal => Some(WindowCommand::SoftResetTerminal),
            KeyActionId::HardResetTerminal => Some(WindowCommand::ResetTerminal),
            KeyActionId::ReloadConfig => Some(WindowCommand::ReloadConfig),
            KeyActionId::SelectAll => Some(WindowCommand::SelectAll),
            KeyActionId::ToggleSelectionMode => Some(WindowCommand::ToggleSelectionMode),
            KeyActionId::Find => Some(WindowCommand::Find),
            KeyActionId::FindNext => Some(WindowCommand::FindNext),
            KeyActionId::FindPrevious => Some(WindowCommand::FindPrevious),
            KeyActionId::FindSelection => Some(WindowCommand::FindSelection),
            KeyActionId::CommandPalette => Some(WindowCommand::CommandPalette),
            other => other.tab_index().map(WindowCommand::SelectTabIndex),
        }
    }

    pub(super) fn from_popover_action(action: &PopoverAction) -> Option<WindowCommand> {
        match action {
            PopoverAction::SelectWorkspace(ws_id) => {
                Some(WindowCommand::SelectWorkspace(ws_id.clone()))
            }
            PopoverAction::CreateWorkspace => Some(WindowCommand::CreateWorkspace),
            PopoverAction::SelectTheme(name) => Some(WindowCommand::SelectTheme(name.clone())),
            PopoverAction::PrevTheme => Some(WindowCommand::PrevTheme),
            PopoverAction::NextTheme => Some(WindowCommand::NextTheme),
            PopoverAction::FontSizeDecrease => Some(WindowCommand::FontSizeDecrease),
            PopoverAction::FontSizeIncrease => Some(WindowCommand::FontSizeIncrease),
            PopoverAction::FontSizeReset => Some(WindowCommand::FontSizeReset),
            PopoverAction::OpacityDecrease => Some(WindowCommand::OpacityDecrease),
            PopoverAction::OpacityIncrease => Some(WindowCommand::OpacityIncrease),
            PopoverAction::ToggleRemoteServer => Some(WindowCommand::ToggleRemoteServer),
            PopoverAction::OpenConfigFile => Some(WindowCommand::OpenConfigFile),
            PopoverAction::StopServerConfirm => Some(WindowCommand::StopServer),
            PopoverAction::FitRemotePty => Some(WindowCommand::FitRemotePty),
            PopoverAction::OpenSshSettings => {
                Some(WindowCommand::OpenSettings(Some(SettingsCategory::Ssh)))
            }
            _ => None,
        }
    }

    pub(super) fn from_context_menu_tab_new(tab_id: TabId) -> WindowCommand {
        WindowCommand::NewTab {
            source_tab_id: Some(tab_id),
            custom_title: None,
            initial_command: None,
        }
    }
}

impl WindowSessionView {
    /// Handles a clicked chrome, popover, modal, context-menu, or inline-rename `HitTarget`.
    pub fn handle_hit_target(&mut self, target: HitTarget) -> ViewEffects {
        self.handle_hit_target_at(target, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::handle_hit_target`].
    pub fn handle_hit_target_at(&mut self, target: HitTarget, now: Instant) -> ViewEffects {
        let mut eff = ViewEffects::default();

        // Clicking anywhere outside an active inline tab rename field cancels editing cleanly.
        if !matches!(target, HitTarget::InlineTabRenameField(_)) && self.overlays.inline_tab_rename().is_some()
        {
            let _ = self.overlays.take_inline_rename();
            self.mark_dirty();
        }

        // Clicking anywhere outside the Search Bar unfocuses it while keeping highlights visible.
        if !matches!(
            target,
            HitTarget::SearchBarSurface
                | HitTarget::SearchBarInput
                | HitTarget::SearchBarToggleCase
                | HitTarget::SearchBarToggleRegex
                | HitTarget::SearchBarClose
        ) {
            self.unfocus_search_bar();
        }

        match target {
            HitTarget::SearchBarSurface => {}
            HitTarget::SearchBarInput => {
                if self.search.visible {
                    self.search.focused = true;
                    self.overlays.set_popover(PopoverKind::None);
                    let _ = self.overlays.take_context_menu();
                    let _ = self.overlays.take_inline_rename();
                    self.exit_selection_mode(false);
                    self.mark_dirty();
                }
            }
            HitTarget::SearchBarToggleCase => {
                if self.search.visible {
                    self.search.case_sensitive = !self.search.case_sensitive;
                    self.run_search_now(false);
                }
            }
            HitTarget::SearchBarToggleRegex => {
                if self.search.visible {
                    self.search.regex_mode = !self.search.regex_mode;
                    self.run_search_now(false);
                }
            }
            HitTarget::SearchBarClose => {
                self.close_search_bar();
            }
            HitTarget::InlineTabRenameField(_) => {}
            HitTarget::ContextMenuBackdrop => {
                if self.overlays.take_context_menu().is_some() {
                    self.mark_dirty();
                }
            }
            HitTarget::ContextMenuItem(action) => {
                if action == ContextMenuAction::TabMoveToSubmenu {
                    if self.overlays.open_context_menu_submenu(None) {
                        self.mark_dirty();
                    }
                } else if let Some(menu) = self.overlays.take_context_menu() {
                    self.activate_context_menu_item(menu, action, now, &mut eff);
                }
            }
            HitTarget::ModalBackdrop => {
                self.dismiss_modal_if_allowed(false, &mut eff);
            }
            HitTarget::ModalSurface => {}
            HitTarget::ModalItem(modal_action) => {
                self.apply_modal_action(modal_action, now, &mut eff);
            }
            HitTarget::WorkspaceButton => {
                let _ = self.overlays.toggle_workspace_popover();
                self.mark_dirty();
            }
            HitTarget::SettingsButton => {
                let _ = self.overlays.take_context_menu();
                if matches!(*self.overlays.modal(), ActiveModal::Settings { .. }) {
                    self.replace_active_modal(ActiveModal::None, &mut eff);
                } else {
                    eff.merge(self.execute_at(WindowCommand::OpenSettings(None), now));
                }
            }
            HitTarget::Tab(tab_id) => {
                eff.merge(self.execute_at(WindowCommand::SelectTab(tab_id), now));
            }
            HitTarget::TabClose(tab_id) => {
                self.overlays.set_popover(PopoverKind::None);
                let _ = self.overlays.take_context_menu();
                self.overlays.set_icon_picker_workspace(None);
                self.request_close_tab(tab_id, &mut eff);
                self.mark_dirty();
            }
            HitTarget::EmptyStateNewTab | HitTarget::NewTabButton => {
                self.overlays.set_popover(PopoverKind::None);
                let _ = self.overlays.take_context_menu();
                self.overlays.set_icon_picker_workspace(None);
                eff.merge(self.execute_at(
                    WindowCommand::NewTab {
                        source_tab_id: None,
                        custom_title: None,
                        initial_command: None,
                    },
                    now,
                ));
                self.mark_dirty();
            }
            HitTarget::ExitBannerRestart(tab_id) => {
                if let Ok(f) = WireFrame::client_control(&ClientControl::RestartTab { tab_id }) {
                    eff.outbound.push(f);
                }
                self.mark_dirty();
            }
            HitTarget::CaptionClose => {
                eff.actions.push(ClientAction::CloseWindow);
            }
            HitTarget::PopoverItem(action) => {
                self.apply_popover_action(action, now, &mut eff);
            }
            HitTarget::PopoverBackground => {}
            HitTarget::Terminal
            | HitTarget::WindowDrag
            | HitTarget::None
            | HitTarget::TrafficLights
            | HitTarget::CaptionMin
            | HitTarget::CaptionMax => {
                if self.overlays.popover() != PopoverKind::None {
                    self.overlays.set_popover(PopoverKind::None);
                    self.mark_dirty();
                }
                if self.overlays.take_context_menu().is_some() {
                    self.mark_dirty();
                }
            }
        }

        eff
    }

    /// Completes a press-and-hold interaction on top-bar `+`.
    pub fn end_new_tab_press(&mut self, release_hit: HitTarget) -> (bool, ViewEffects) {
        self.end_new_tab_press_at(release_hit, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::end_new_tab_press`].
    pub fn end_new_tab_press_at(
        &mut self,
        release_hit: HitTarget,
        now: Instant,
    ) -> (bool, ViewEffects) {
        let mut eff = ViewEffects::default();
        let Some(press) = self.overlays.take_new_tab_press() else {
            return (false, eff);
        };
        if !press.triggered_long_press {
            if release_hit == HitTarget::NewTabButton {
                if now >= press.deadline {
                    self.open_ssh_popover();
                    eff.actions.push(ClientAction::Redraw);
                    return (true, eff);
                }
                self.overlays.set_popover(PopoverKind::None);
                let _ = self.overlays.take_context_menu();
                self.overlays.set_icon_picker_workspace(None);
                eff.merge(self.execute_at(
                    WindowCommand::NewTab {
                        source_tab_id: None,
                        custom_title: None,
                        initial_command: None,
                    },
                    now,
                ));
                self.mark_dirty();
            }
            return (true, eff);
        }
        if let HitTarget::PopoverItem(act) = release_hit {
            self.apply_popover_action(act, now, &mut eff);
        }
        (true, eff)
    }

    /// Executes a unified [`WindowCommand`] across all input surfaces.
    pub fn execute(&mut self, cmd: WindowCommand) -> ViewEffects {
        self.execute_at(cmd, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::execute`].
    pub fn execute_at(&mut self, cmd: WindowCommand, now: Instant) -> ViewEffects {
        let mut eff = ViewEffects::default();
        match cmd {
            WindowCommand::QuitGui => {
                eff.merge(self.open_quit_confirm_at(now));
            }
            WindowCommand::QuitStopServer => {
                if self.is_remote {
                    eff.actions.push(ClientAction::QuitGuiOnly);
                } else {
                    eff.merge(self.open_quit_stop_server_confirm());
                }
            }
            WindowCommand::NewWindow => {
                eff.actions.push(ClientAction::OpenNewWindow);
            }
            WindowCommand::CloseWindow => {
                eff.actions.push(ClientAction::CloseWindow);
            }
            WindowCommand::NextWindow => {
                eff.actions.push(ClientAction::NextWindow);
            }
            WindowCommand::MinimizeWindow => {
                eff.actions.push(ClientAction::MinimizeWindow);
            }
            WindowCommand::ToggleFullscreen => {
                eff.actions.push(ClientAction::ToggleFullscreen);
            }
            WindowCommand::NewTab {
                source_tab_id,
                custom_title,
                initial_command,
            } => {
                self.overlays.set_popover(PopoverKind::None);
                enqueue_create_tab_from_source(
                    self,
                    source_tab_id,
                    custom_title,
                    initial_command,
                    &mut eff.outbound,
                );
                self.mark_dirty();
            }
            WindowCommand::CloseTab(tab_id_opt) => {
                if let Some(tab_id) = tab_id_opt.or_else(|| self.viewed_tab_id.clone()) {
                    self.request_close_tab(tab_id, &mut eff);
                    self.mark_dirty();
                }
            }
            WindowCommand::ReopenClosedTab => {
                enqueue_reopen_closed_tab(self, &mut eff.outbound);
            }
            WindowCommand::CloseOtherTabs => {
                if let Some(active_id) = self.viewed_tab_id.clone() {
                    let others: Vec<TabId> = self
                        .viewed_workspace_tabs()
                        .into_iter()
                        .map(|t| t.id.clone())
                        .filter(|id| id != &active_id)
                        .collect();
                    match others.len() {
                        0 => {}
                        1 => self.request_close_tab(others[0].clone(), &mut eff),
                        _ => {
                            self.replace_active_modal(
                                ActiveModal::ConfirmCloseOtherTabs { tab_ids: others },
                                &mut eff,
                            );
                        }
                    }
                }
            }
            WindowCommand::PrevTab | WindowCommand::NextTab => {
                let tabs = self.viewed_workspace_tabs();
                if tabs.len() > 1 {
                    let idx = self
                        .viewed_tab_id
                        .as_deref()
                        .and_then(|aid| tabs.iter().position(|t| t.id == aid))
                        .unwrap_or(0);
                    let next_idx = if matches!(cmd, WindowCommand::PrevTab) {
                        (idx + tabs.len() - 1) % tabs.len()
                    } else {
                        (idx + 1) % tabs.len()
                    };
                    let target = tabs[next_idx].id.clone();
                    eff.outbound.extend(self.select_tab(target));
                }
            }
            WindowCommand::MoveTabLeft | WindowCommand::MoveTabRight => {
                if let (Some(ws_id), Some(tab_id)) =
                    (self.viewed_workspace_id.clone(), self.viewed_tab_id.clone())
                {
                    let tabs = self.viewed_workspace_tabs();
                    if let Some(idx) = tabs.iter().position(|t| t.id == tab_id) {
                        let target = if matches!(cmd, WindowCommand::MoveTabLeft) {
                            idx.checked_sub(1)
                        } else if idx + 1 < tabs.len() {
                            Some(idx + 1)
                        } else {
                            None
                        };
                        if let Some(new_index) = target
                            && let Ok(f) = WireFrame::client_control(&ClientControl::ReorderTab {
                                workspace_id: ws_id,
                                tab_id,
                                new_index,
                            })
                        {
                            eff.outbound.push(f);
                            self.mark_dirty();
                        }
                    }
                }
            }
            WindowCommand::ToggleSshPopover => {
                if self.overlays.popover() == PopoverKind::SshHosts {
                    self.overlays.close_ssh_popover();
                    self.mark_dirty();
                } else {
                    self.open_ssh_popover();
                }
            }
            WindowCommand::OpenSettings(category) => {
                let _ = self.overlays.take_context_menu();
                if let Ok(f) = WireFrame::client_control(&ClientControl::QueryServerStatus) {
                    eff.outbound.push(f);
                }
                match category {
                    Some(cat) => eff.merge(self.open_settings_category(cat)),
                    None => eff.merge(self.open_settings()),
                }
            }
            WindowCommand::ToggleWorkspacePopover => {
                if self.overlays.popover() != PopoverKind::Workspace {
                    self.unfocus_search_bar();
                }
                let _ = self.overlays.toggle_workspace_popover();
                self.mark_dirty();
            }
            WindowCommand::SelectTab(tab_id) => {
                let _ = self.overlays.dismiss_transient_overlays();
                eff.outbound.extend(self.select_tab(tab_id));
            }
            WindowCommand::SelectTabIndex(idx) => {
                if let Some(tab_id) = self.viewed_workspace_tabs().get(idx).map(|t| t.id.clone()) {
                    eff.outbound.extend(self.select_tab(tab_id));
                }
            }
            WindowCommand::SelectWorkspace(ws_id) => {
                eff.outbound.extend(self.select_workspace(ws_id));
            }
            WindowCommand::CreateWorkspace => {
                self.overlays.set_pending_delete_workspace(None);
                self.overlays.set_icon_picker_workspace(None);
                if let Some(f) = self.build_create_workspace_frame(None) {
                    eff.outbound.push(f);
                }
                self.mark_dirty();
            }
            WindowCommand::CreateNamedWorkspace(name) => {
                if let Some(f) = self.build_create_workspace_frame(Some(name)) {
                    eff.outbound.push(f);
                }
            }
            WindowCommand::RenameTab {
                tab_id,
                custom_title,
            } => {
                let normalized = custom_title.and_then(|s| {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    }
                });
                if let Ok(f) = WireFrame::client_control(&ClientControl::RenameTab {
                    tab_id,
                    custom_title: normalized,
                }) {
                    eff.outbound.push(f);
                }
            }
            WindowCommand::MoveTabToWorkspace {
                tab_id,
                target_workspace_id,
            } => {
                if let Ok(f) = WireFrame::client_control(&ClientControl::MoveTabToWorkspace {
                    tab_id,
                    target_workspace_id,
                }) {
                    eff.outbound.push(f);
                }
            }
            WindowCommand::RenameWorkspace { workspace_id, name } => {
                let normalized = name.and_then(|s| {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    }
                });
                if let Ok(f) = WireFrame::client_control(&ClientControl::UpdateWorkspace {
                    workspace_id,
                    name: Some(normalized),
                    color: None,
                    icon: None,
                }) {
                    eff.outbound.push(f);
                }
            }
            WindowCommand::FontSizeDecrease => {
                let next = (self.local_config.font_size - 1.0).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                self.prepare_config_commit(
                    &[ConfigPatch::FontSize(next)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            WindowCommand::FontSizeIncrease => {
                let next = (self.local_config.font_size + 1.0).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                self.prepare_config_commit(
                    &[ConfigPatch::FontSize(next)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            WindowCommand::FontSizeReset => {
                self.prepare_config_commit(
                    &[ConfigPatch::FontSize(DEFAULT_FONT_SIZE)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            WindowCommand::UiFontSizeDecrease => {
                let next = (self.local_config.ui_font_size - 1.0)
                    .clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE);
                self.prepare_config_commit(
                    &[ConfigPatch::UiFontSize(next)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            WindowCommand::UiFontSizeIncrease => {
                let next = (self.local_config.ui_font_size + 1.0)
                    .clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE);
                self.prepare_config_commit(
                    &[ConfigPatch::UiFontSize(next)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            WindowCommand::UiFontSizeReset => {
                self.prepare_config_commit(
                    &[ConfigPatch::UiFontSize(DEFAULT_UI_FONT_SIZE)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            WindowCommand::OpacityDecrease => {
                let raw = (self.local_config.opacity - 0.05).clamp(MIN_OPACITY, MAX_OPACITY);
                let next = (raw * 20.0).round() / 20.0;
                self.prepare_config_commit(
                    &[ConfigPatch::Opacity(next)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            WindowCommand::OpacityIncrease => {
                let raw = (self.local_config.opacity + 0.05).clamp(MIN_OPACITY, MAX_OPACITY);
                let next = (raw * 20.0).round() / 20.0;
                self.prepare_config_commit(
                    &[ConfigPatch::Opacity(next)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            WindowCommand::ScrollLineUp => {
                let _ = self.on_scroll(-1);
            }
            WindowCommand::ScrollLineDown => {
                let _ = self.on_scroll(1);
            }
            WindowCommand::ScrollPageUp => {
                let rows = self
                    .viewed_tab_id
                    .as_deref()
                    .and_then(|tid| self.replica_terminal(tid))
                    .map(|t| t.size().1)
                    .unwrap_or(25);
                let _ = self.on_scroll(-(rows.saturating_sub(1).max(1) as isize));
            }
            WindowCommand::ScrollPageDown => {
                let rows = self
                    .viewed_tab_id
                    .as_deref()
                    .and_then(|tid| self.replica_terminal(tid))
                    .map(|t| t.size().1)
                    .unwrap_or(25);
                let _ = self.on_scroll(rows.saturating_sub(1).max(1) as isize);
            }
            WindowCommand::ScrollToTop => {
                let _ = self.scroll_to_top();
            }
            WindowCommand::ScrollToBottom => {
                let _ = self.scroll_to_bottom();
            }
            WindowCommand::ReloadConfig => {
                eff.runtime_ops.push(RuntimeOp::ReloadConfig);
            }
            WindowCommand::ClearScrollback => {
                if let Some(tab_id) = self.viewed_tab_id.clone()
                    && let Ok(f) =
                        WireFrame::client_control(&ClientControl::ClearScrollback { tab_id })
                {
                    eff.outbound.push(f);
                    self.mark_dirty();
                }
            }
            WindowCommand::SoftResetTerminal => {
                if let Some(tab_id) = self.viewed_tab_id.clone()
                    && let Ok(f) =
                        WireFrame::client_control(&ClientControl::SoftResetTerminal { tab_id })
                {
                    eff.outbound.push(f);
                    self.mark_dirty();
                }
            }
            WindowCommand::ResetTerminal => {
                if let Some(tab_id) = self.viewed_tab_id.clone()
                    && let Ok(f) =
                        WireFrame::client_control(&ClientControl::ResetTerminal { tab_id })
                {
                    eff.outbound.push(f);
                    self.mark_dirty();
                }
            }
            WindowCommand::FitRemotePty => {
                self.overlays.set_popover(PopoverKind::None);
                eff.outbound.extend(self.manual_fit());
            }
            WindowCommand::ToggleRemoteServer => {
                if !self.is_remote {
                    let lang = self.resolved_language();
                    if self.local_config.remote.enabled {
                        self.prepare_config_commit(
                            &[ConfigPatch::RemoteEnabled(false)],
                            ConfigCommitPostAction::None,
                            &mut eff,
                        );
                    } else {
                        let current_pw = self.local_config.remote.password.clone();
                        if current_pw.is_empty() {
                            match generate_remote_password() {
                                Ok(new_pw) => {
                                    let patches = [
                                        ConfigPatch::RemotePassword(new_pw.clone()),
                                        ConfigPatch::RemoteEnabled(true),
                                    ];
                                    self.prepare_config_commit(
                                        &patches,
                                        ConfigCommitPostAction::SetPasswordFieldAndNotice {
                                            password: new_pw,
                                            notice: StrKey::RuntimeRemoteEnabledGeneratedPw,
                                        },
                                        &mut eff,
                                    );
                                }
                                Err(e) => {
                                    let err_str = e.to_string();
                                    set_settings_notice(
                                        self,
                                        tf(
                                            lang,
                                            StrKey::RuntimeFailedGeneratePassword,
                                            &[("detail", err_str.as_str())],
                                        ),
                                    );
                                }
                            }
                        } else if current_pw.chars().count() < MIN_REMOTE_PASSWORD_LEN {
                            let min_str = MIN_REMOTE_PASSWORD_LEN.to_string();
                            set_settings_notice(
                                self,
                                tf(
                                    lang,
                                    StrKey::RuntimeRemotePasswordTooShort,
                                    &[("min", min_str.as_str())],
                                ),
                            );
                        } else {
                            self.prepare_config_commit(
                                &[ConfigPatch::RemoteEnabled(true)],
                                ConfigCommitPostAction::None,
                                &mut eff,
                            );
                        }
                    }
                }
            }
            WindowCommand::OpenConfigFile => {
                self.overlays.set_popover(PopoverKind::None);
                self.mark_dirty();
                eff.actions.push(ClientAction::OpenConfigFile(
                    self.config_path()
                        .map(std::path::Path::to_path_buf)
                        .unwrap_or_default(),
                ));
            }
            WindowCommand::StopServer => {
                if !self.is_remote {
                    self.overlays.set_pending_stop_server_confirm(false);
                    self.overlays.set_popover(PopoverKind::None);
                    self.mark_dirty();
                    eff.runtime_ops.push(RuntimeOp::ShutdownServer);
                }
            }
            WindowCommand::SelectTheme(name) => {
                self.prepare_config_commit(
                    &[ConfigPatch::Theme(name)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            WindowCommand::PrevTheme => {
                if !self.available_themes.is_empty() {
                    let cur = self
                        .available_themes
                        .iter()
                        .position(|t| t == &self.resolved_theme.name)
                        .unwrap_or(0);
                    let next = if cur == 0 {
                        self.available_themes.len() - 1
                    } else {
                        cur - 1
                    };
                    let name = self.available_themes[next].clone();
                    self.prepare_config_commit(
                        &[ConfigPatch::Theme(name)],
                        ConfigCommitPostAction::None,
                        &mut eff,
                    );
                }
            }
            WindowCommand::NextTheme => {
                if !self.available_themes.is_empty() {
                    let cur = self
                        .available_themes
                        .iter()
                        .position(|t| t == &self.resolved_theme.name)
                        .unwrap_or(0);
                    let next = (cur + 1) % self.available_themes.len();
                    let name = self.available_themes[next].clone();
                    self.prepare_config_commit(
                        &[ConfigPatch::Theme(name)],
                        ConfigCommitPostAction::None,
                        &mut eff,
                    );
                }
            }
            WindowCommand::CopySelection => {
                if let Some(text) = self.copy_selection() {
                    eff.actions.push(ClientAction::CopyClipboard(text));
                }
            }
            WindowCommand::Paste => {
                eff.actions.push(ClientAction::RequestPaste { escaped: false });
            }
            WindowCommand::PasteEscaped => {
                eff.actions.push(ClientAction::RequestPaste { escaped: true });
            }
            WindowCommand::SelectAll => {
                let _ = self.select_all_active();
            }
            WindowCommand::ToggleSelectionMode => {
                if self.is_selection_mode_active() {
                    self.exit_selection_mode(true);
                } else {
                    self.enter_selection_mode();
                }
            }
            WindowCommand::Find => {
                self.open_search_bar(None, true);
            }
            WindowCommand::FindSelection => {
                let sel = self.copy_selection().filter(|s| !s.is_empty());
                self.open_search_bar(sel, true);
            }
            WindowCommand::FindNext => {
                if self.search.visible {
                    self.step_search_match(true);
                } else if !self.search.last_query.is_empty() {
                    self.open_search_bar(None, false);
                    self.step_search_match(true);
                } else {
                    self.open_search_bar(None, true);
                }
            }
            WindowCommand::FindPrevious => {
                if self.search.visible {
                    self.step_search_match(false);
                } else if !self.search.last_query.is_empty() {
                    self.open_search_bar(None, false);
                    self.step_search_match(false);
                } else {
                    self.open_search_bar(None, true);
                }
            }
            WindowCommand::CommandPalette => {
                let field = TextFieldState::new(String::new())
                    .with_placeholder(t(self.resolved_language(), KeyActionId::CommandPalette.str_key()));
                self.replace_active_modal(
                    ActiveModal::CommandPalette {
                        field,
                        selected: 0,
                        scroll_y: 0.0,
                    },
                    &mut eff,
                );
            }
        }
        eff
    }


    /// Single-lock OS menu command execution following the unified focus priority gate.
    pub fn execute_menu_command(&mut self, cmd: WindowCommand) -> ViewEffects {
        if self.is_recording_shortcut() {
            return ViewEffects::default();
        }
        match cmd {
            WindowCommand::QuitGui => {
                if matches!(
                    *self.overlays.modal(),
                    ActiveModal::ConfirmQuit { .. } | ActiveModal::ConfirmQuitStopServer
                ) {
                    return ViewEffects::default();
                }
                self.execute(cmd)
            }
            WindowCommand::QuitStopServer => {
                if self.is_remote
                    || matches!(
                        *self.overlays.modal(),
                        ActiveModal::ConfirmQuit { .. } | ActiveModal::ConfirmQuitStopServer
                    )
                {
                    return ViewEffects::default();
                }
                self.execute(cmd)
            }
            _ => {
                if self.is_capturing_input_modal()
                    || (matches!(cmd, WindowCommand::OpenSettings(_))
                        && self.is_search_bar_focused())
                {
                    return ViewEffects::default();
                }
                self.execute(cmd)
            }
        }
    }

    pub(super) fn build_create_workspace_frame(&self, name: Option<String>) -> Option<WireFrame> {
        let (cols, rows, cw, ch) = self.compute_grid_for_banner(false);
        let used_icons: Vec<&str> = self.workspaces.iter().map(|w| w.icon.as_str()).collect();
        let icon = pick_random_workspace_icon_id(&used_icons).to_string();
        WireFrame::client_control(&ClientControl::CreateWorkspace {
            name,
            color: WORKSPACE_COLOR_CYCLE[0].to_string(),
            icon,
            cwd: None,
            cols: Some(cols),
            rows: Some(rows),
            cell_w_px: Some(cw),
            cell_h_px: Some(ch),
            custom_title: None,
            initial_command: None,
        })
        .ok()
    }

    pub(super) fn handle_selection_mode_key(
        &mut self,
        mods: KeyMods,
        key: KeyCode,
        is_macos: bool,
        eff: &mut ViewEffects,
    ) {
        use crate::session_view::SelectionKeyIntent;

        let Some(intent) = self.selection_mode_key_intent(mods, key, is_macos) else {
            return;
        };
        match intent {
            SelectionKeyIntent::Exit { clear_selection } => {
                self.exit_selection_mode(clear_selection);
            }
            SelectionKeyIntent::CopyAndExit => {
                if let Some(text) = self.copy_selection() {
                    eff.actions.push(ClientAction::CopyClipboard(text));
                }
                self.exit_selection_mode(false);
            }
            SelectionKeyIntent::Toggle(gran) => self.selection_mode_toggle_granularity(gran),
            SelectionKeyIntent::Move { target, extend } => {
                self.selection_mode_move(target, extend);
            }
            SelectionKeyIntent::Ignore => {}
        }
    }


    pub(super) fn activate_context_menu_item(
        &mut self,
        menu: ContextMenuState,
        action: ContextMenuAction,
        now: Instant,
        eff: &mut ViewEffects,
    ) {
        match action {
            ContextMenuAction::Copy => {
                if !menu.selected_text.is_empty() {
                    eff.actions
                        .push(ClientAction::CopyClipboard(menu.selected_text));
                }
            }
            ContextMenuAction::Paste => {
                if menu.can_paste {
                    eff.actions
                        .push(ClientAction::RequestPaste { escaped: false });
                }
            }
            ContextMenuAction::Search => {
                if let Some(url) = build_search_url(
                    &self.local_config.content.search_url_template,
                    &menu.selected_text,
                ) {
                    eff.actions.push(ClientAction::OpenExternalUrl(url));
                } else {
                    let lang = self.resolved_language();
                    self.replace_active_modal(
                        ActiveModal::Notice {
                            title: t(lang, StrKey::RuntimeInvalidSearchUrlTitle).to_string(),
                            message: t(lang, StrKey::RuntimeInvalidSearchUrlBody).to_string(),
                        },
                        eff,
                    );
                }
            }
            ContextMenuAction::TabNew => {
                if let ContextMenuKind::Tab { tab_id, .. } = menu.kind {
                    eff.merge(
                        self.execute_at(CommandRouter::from_context_menu_tab_new(tab_id), now),
                    );
                }
            }
            ContextMenuAction::TabRename => {
                if let ContextMenuKind::Tab { tab_id, .. } = menu.kind {
                    let _ = self.begin_inline_tab_rename(&tab_id);
                }
            }
            ContextMenuAction::TabMoveToWorkspace(target_workspace_id) => {
                if let ContextMenuKind::Tab {
                    tab_id,
                    source_workspace_id,
                } = menu.kind
                    && target_workspace_id != source_workspace_id
                {
                    eff.merge(self.execute_at(
                        WindowCommand::MoveTabToWorkspace {
                            tab_id,
                            target_workspace_id,
                        },
                        now,
                    ));
                }
            }
            ContextMenuAction::TabMoveToSubmenu => {}
        }
        self.mark_dirty();
    }

    pub(super) fn handle_context_menu_key(&mut self, key: KeyCode, now: Instant, eff: &mut ViewEffects) {
        let Some(kind) = self.overlays.context_menu().as_ref().map(|m| m.kind.clone()) else {
            return;
        };
        match kind {
            ContextMenuKind::Selection => match key {
                KeyCode::ArrowUp | KeyCode::ArrowDown => {
                    if self.overlays.step_context_menu_focus(key, &self.workspaces) {
                        self.mark_dirty();
                    }
                }
                KeyCode::Enter => {
                    let Some(action) = self.overlays.enter_context_menu_action(&self.workspaces)
                    else {
                        return;
                    };
                    let menu = self.overlays.take_context_menu().expect("checked some");
                    self.activate_context_menu_item(menu, action, now, eff);
                }
                _ => {
                    let _ = self.overlays.take_context_menu();
                    self.mark_dirty();
                }
            },
            ContextMenuKind::Tab {
                source_workspace_id,
                ..
            } => match key {
                KeyCode::ArrowUp
                | KeyCode::ArrowDown
                | KeyCode::ArrowLeft
                | KeyCode::ArrowRight => {
                    if self.overlays.step_context_menu_focus(key, &self.workspaces) {
                        self.mark_dirty();
                    }
                }
                KeyCode::Enter => {
                    let Some(action) = self.overlays.enter_context_menu_action(&self.workspaces)
                    else {
                        return;
                    };
                    if action == ContextMenuAction::TabMoveToSubmenu {
                        let first_ws = self
                            .workspaces
                            .iter()
                            .position(|ws| ws.id != source_workspace_id);
                        if self.overlays.open_context_menu_submenu(first_ws) {
                            self.mark_dirty();
                        }
                    } else {
                        let menu = self.overlays.take_context_menu().expect("checked some");
                        self.activate_context_menu_item(menu, action, now, eff);
                    }
                }
                _ => {
                    let _ = self.overlays.take_context_menu();
                    self.mark_dirty();
                }
            },
        }
    }

}

pub(crate) fn enqueue_create_tab_from_source(
    view: &mut WindowSessionView,
    explicit_source_tab_id: Option<TabId>,
    custom_title: Option<String>,
    initial_command: Option<String>,
    outbound: &mut Vec<WireFrame>,
) {
    let (cols, rows, cw, ch) = view.compute_grid_for_banner(false);

    let target_ws_id = explicit_source_tab_id
        .as_deref()
        .and_then(|tid| view.tabs.get(tid))
        .map(|t| t.workspace_id.clone())
        .or_else(|| view.viewed_workspace_id.clone());

    if let Some(ws_id) = target_ws_id {
        let source_tab_id = if initial_command.is_some() {
            None
        } else {
            explicit_source_tab_id
                .filter(|tid| view.tabs.get(tid).is_some_and(|t| t.workspace_id == ws_id))
                .or_else(|| {
                    view.viewed_tab_id
                        .as_deref()
                        .and_then(|tid| view.tabs.get(tid))
                        .filter(|t| t.workspace_id == ws_id)
                        .map(|t| t.id.clone())
                })
        };
        let cwd = source_tab_id
            .as_deref()
            .and_then(|tid| view.tabs.get(tid))
            .and_then(|t| t.cwd.clone());
        view.record_pending_new_tab(&ws_id);
        if let Ok(f) = WireFrame::client_control(&ClientControl::CreateTab {
            workspace_id: ws_id,
            source_tab_id,
            cwd,
            cols: Some(cols),
            rows: Some(rows),
            cell_w_px: Some(cw),
            cell_h_px: Some(ch),
            custom_title,
            initial_command,
        }) {
            outbound.push(f);
        }
    } else {
        let used_icons: Vec<&str> = view.workspaces.iter().map(|w| w.icon.as_str()).collect();
        let icon = pick_random_workspace_icon_id(&used_icons).to_string();
        if let Ok(f) = WireFrame::client_control(&ClientControl::CreateWorkspace {
            name: None,
            color: WORKSPACE_COLOR_CYCLE[0].to_string(),
            icon,
            cwd: None,
            cols: Some(cols),
            rows: Some(rows),
            cell_w_px: Some(cw),
            cell_h_px: Some(ch),
            custom_title,
            initial_command,
        }) {
            outbound.push(f);
        }
    }
}

pub(crate) fn enqueue_reopen_closed_tab(view: &WindowSessionView, outbound: &mut Vec<WireFrame>) {
    if view.closed_tab_count == 0 {
        return;
    }
    let (cols, rows, cw, ch) = view.compute_grid_for_banner(false);
    if let Ok(f) = WireFrame::client_control(&ClientControl::ReopenClosedTab {
        workspace_id: view.viewed_workspace_id.clone(),
        cols: Some(cols),
        rows: Some(rows),
        cell_w_px: Some(cw),
        cell_h_px: Some(ch),
    }) {
        outbound.push(f);
    }
}

