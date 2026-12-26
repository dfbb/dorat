//! Deep `WindowSessionView` interaction interface, private `CommandRouter`, and
//! post-I/O reconciliation hooks (config commits, Fixed Access URL, remembered remote login).
//!
//! Invariant: zero disk, clipboard, or transport I/O executes inside `WindowSessionView`.
//! Every side effect exits via [`ViewEffects`] (`outbound`, `actions`, `runtime_ops`).

use std::path::PathBuf;
use std::time::Instant;

use dorat_core::config::{
    Config, ConfigPatch, ConfigWriteError, DEFAULT_FONT_SIZE, DEFAULT_MINIMUM_CONTRAST,
    DEFAULT_UI_FONT_SIZE, MAX_FONT_SIZE, MAX_MINIMUM_CONTRAST, MAX_OPACITY, MAX_UI_FONT_SIZE,
    MIN_FONT_SIZE, MIN_MINIMUM_CONTRAST, MIN_OPACITY, MIN_UI_FONT_SIZE, SshHostValidationError,
    validate_and_normalize_ssh_host,
};
use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::icons::pick_random_workspace_icon_id;
use dorat_core::keybindings::{KeyActionId, KeyBinding, KeyCode, KeyMods};
use dorat_core::protocol::{
    ClientControl, RemoteHostConfigPatch, ValidatedHostConfigPatch, WireFrame,
};
use dorat_core::security::{
    MIN_REMOTE_PASSWORD_LEN, SecurityError, generate_remote_password,
    parse_remote_host_with_token,
};
use dorat_core::workspace::{TabId, WorkspaceId, tab_close_guard_info};
use dorat_vt::KeyInput;

use crate::chrome::{HitTarget, PopoverAction, PopoverKind};
use crate::content_processor::build_search_url;
use crate::modals::{
    ActiveModal, ContextMenuAction, ContextMenuKind, FontBrowserTarget, ModalAction,
    RemoteLoginReturn, SettingsCategory, SettingsFieldId,
};
use crate::runtime::ClientAction;
use crate::session_view::{ViewEffects, WindowSessionView};
use crate::text_field::TextFieldKeyResult;

const WORKSPACE_COLOR_CYCLE: &[&str] = &[
    "#89b4fa", "#a6e3a1", "#f9e2af", "#f38ba8", "#cba6f7", "#94e2d5", "#fab387",
];

/// Input packet for a single-lock [`WindowSessionView::handle_key_down`] dispatch.
#[derive(Debug, Clone)]
pub struct KeyDownInput {
    pub mods: KeyMods,
    pub key: KeyCode,
    pub is_macos: bool,
    pub has_marked_text: bool,
    /// Optional raw VT key event used to encode unmatched keys (or bare `Ctrl+C` when Copy has
    /// no selection) in the same lock as keybinding/modal evaluation.
    pub key_input: Option<KeyInput>,
}

/// Outcome returned to native shells from [`WindowSessionView::handle_key_down`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOutcome {
    Consumed,
    RequestPaste { text_only: bool },
    /// Focused text field or terminal with active IME composition should run OS text input.
    TextInput,
    PassThrough,
}

/// Unified command surface shared by OS menus, keybindings, popovers, and context menus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowCommand {
    QuitGui,
    QuitStopServer,
    NewWindow,
    MinimizeWindow,
    NewTab {
        source_tab_id: Option<TabId>,
        custom_title: Option<String>,
        initial_command: Option<String>,
    },
    CloseTab(Option<TabId>),
    ReopenClosedTab,
    ToggleSshPopover,
    OpenSettings(Option<SettingsCategory>),
    ToggleWorkspacePopover,
    SelectTab(TabId),
    SelectTabIndex(usize),
    SelectWorkspace(WorkspaceId),
    CreateWorkspace,
    FontSizeDecrease,
    FontSizeIncrease,
    FontSizeReset,
    UiFontSizeDecrease,
    UiFontSizeIncrease,
    UiFontSizeReset,
    OpacityDecrease,
    OpacityIncrease,
    ScrollPageUp,
    ScrollPageDown,
    ResetTerminal,
    FitRemotePty,
    ToggleRemoteServer,
    OpenConfigFile,
    StopServer,
    SelectTheme(String),
    PrevTheme,
    NextTheme,
    CopySelection,
}

/// Deferred off-lock runtime operation emitted by `WindowSessionView`.
#[derive(Debug, Clone)]
pub enum RuntimeOp {
    CommitConfig(ConfigCommit),
    CopyFixedUrl { state_dir: PathBuf },
    LoadRememberedRemoteUrl,
    SaveRememberedRemoteUrl { raw_url: String },
    ClearRememberedRemoteUrl,
    CancelRemote,
    RetryRemote,
    ShutdownServer,
}

/// Deferred write-then-apply config transaction executed off-lock by `ClientRuntime`.
#[derive(Debug, Clone)]
pub struct ConfigCommit {
    base_config: Config,
    local_patches: Vec<ConfigPatch>,
    remote_patches: Vec<ValidatedHostConfigPatch>,
    post_action: ConfigCommitPostAction,
}

impl ConfigCommit {
    pub(crate) fn base_config(&self) -> &Config {
        &self.base_config
    }

    pub(crate) fn local_patches(&self) -> &[ConfigPatch] {
        &self.local_patches
    }
}

/// Post-commit UI updates applied only when a [`ConfigCommit`] succeeds.
#[derive(Debug, Clone, Default)]
pub enum ConfigCommitPostAction {
    #[default]
    None,
    LanguageChanged,
    SetPasswordFieldAndNotice {
        password: String,
        notice: StrKey,
    },
    Notice(String),
    ResetSshForm {
        notice: Option<String>,
    },
    AdjustSshEditIndexAfterDelete {
        deleted_idx: usize,
        notice: StrKey,
    },
}

/// Outcome of off-lock Fixed Access URL identity load/build for [`WindowSessionView::apply_fixed_url_result`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixedUrlResult {
    Ok(String),
    Err(String),
}

struct CommandRouter;

impl CommandRouter {
    fn from_key_action(action: KeyActionId) -> Option<WindowCommand> {
        match action {
            KeyActionId::QuitGui => Some(WindowCommand::QuitGui),
            KeyActionId::QuitStopServer => Some(WindowCommand::QuitStopServer),
            KeyActionId::NewWindow => Some(WindowCommand::NewWindow),
            KeyActionId::MinimizeWindow => Some(WindowCommand::MinimizeWindow),
            KeyActionId::NewTab => Some(WindowCommand::NewTab {
                source_tab_id: None,
                custom_title: None,
                initial_command: None,
            }),
            KeyActionId::CloseTab => Some(WindowCommand::CloseTab(None)),
            KeyActionId::ReopenClosedTab => Some(WindowCommand::ReopenClosedTab),
            KeyActionId::OpenSshMenu => Some(WindowCommand::ToggleSshPopover),
            KeyActionId::OpenSettings => Some(WindowCommand::OpenSettings(None)),
            KeyActionId::ToggleWorkspace => Some(WindowCommand::ToggleWorkspacePopover),
            KeyActionId::Copy => Some(WindowCommand::CopySelection),
            KeyActionId::Paste => None,
            KeyActionId::FontSizeIncrease => Some(WindowCommand::FontSizeIncrease),
            KeyActionId::FontSizeDecrease => Some(WindowCommand::FontSizeDecrease),
            KeyActionId::FontSizeReset => Some(WindowCommand::FontSizeReset),
            KeyActionId::ScrollPageUp => Some(WindowCommand::ScrollPageUp),
            KeyActionId::ScrollPageDown => Some(WindowCommand::ScrollPageDown),
            KeyActionId::ResetTerminal => Some(WindowCommand::ResetTerminal),
            other => other.tab_index().map(WindowCommand::SelectTabIndex),
        }
    }

    fn from_popover_action(action: &PopoverAction) -> Option<WindowCommand> {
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

    fn from_context_menu_tab_new(tab_id: TabId) -> WindowCommand {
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

        match target {
            HitTarget::InlineTabRenameField(_) => {}
            HitTarget::ContextMenuBackdrop => {
                if self.overlays.take_context_menu().is_some() {
                    self.mark_dirty();
                }
            }
            HitTarget::ContextMenuItem(action) => {
                if action == ContextMenuAction::TabMoveToSubmenu {
                    if let Some(menu) = self.overlays.context_menu_mut() {
                        menu.submenu_open = true;
                        self.mark_dirty();
                    }
                } else if let Some(menu) = self.overlays.take_context_menu() {
                    match action {
                        ContextMenuAction::Copy => {
                            if !menu.selected_text.is_empty() {
                                eff.actions
                                    .push(ClientAction::CopyClipboard(menu.selected_text));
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
                                        title: t(lang, StrKey::RuntimeInvalidSearchUrlTitle)
                                            .to_string(),
                                        message: t(lang, StrKey::RuntimeInvalidSearchUrlBody)
                                            .to_string(),
                                    },
                                    &mut eff,
                                );
                            }
                        }
                        ContextMenuAction::TabNew => {
                            if let ContextMenuKind::Tab { tab_id, .. } = menu.kind {
                                eff.merge(
                                    self.execute_at(
                                        CommandRouter::from_context_menu_tab_new(tab_id),
                                        now,
                                    ),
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
                                && let Ok(f) =
                                    WireFrame::client_control(&ClientControl::MoveTabToWorkspace {
                                        tab_id,
                                        target_workspace_id,
                                    })
                            {
                                eff.outbound.push(f);
                            }
                        }
                        ContextMenuAction::TabMoveToSubmenu => {}
                    }
                    self.mark_dirty();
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
                let _ = self.overlays.take_context_menu();
                self.overlays.set_popover(if self.overlays.popover() == PopoverKind::Workspace {
                    PopoverKind::None
                } else {
                    PopoverKind::Workspace
                });
                self.pending_delete_workspace = None;
                self.icon_picker_workspace = None;
                self.pending_stop_server_confirm = false;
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
                self.icon_picker_workspace = None;
                self.request_close_tab(tab_id, &mut eff);
                self.mark_dirty();
            }
            HitTarget::EmptyStateNewTab | HitTarget::NewTabButton => {
                self.overlays.set_popover(PopoverKind::None);
                let _ = self.overlays.take_context_menu();
                self.icon_picker_workspace = None;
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
                    self.pending_delete_workspace = None;
                    self.icon_picker_workspace = None;
                    self.pending_stop_server_confirm = false;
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
        let Some(press) = self.new_tab_press.take() else {
            return (false, eff);
        };
        if !press.triggered_long_press {
            if release_hit == HitTarget::NewTabButton {
                self.overlays.set_popover(PopoverKind::None);
                let _ = self.overlays.take_context_menu();
                self.icon_picker_workspace = None;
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
            WindowCommand::MinimizeWindow => {
                eff.actions.push(ClientAction::MinimizeWindow);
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
            WindowCommand::ToggleSshPopover => {
                if self.overlays.popover() == PopoverKind::SshHosts {
                    self.overlays.set_popover(PopoverKind::None);
                    self.new_tab_press = None;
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
                self.overlays.set_popover(if self.overlays.popover() == PopoverKind::Workspace {
                    PopoverKind::None
                } else {
                    PopoverKind::Workspace
                });
                self.icon_picker_workspace = None;
                self.mark_dirty();
            }
            WindowCommand::SelectTab(tab_id) => {
                self.overlays.set_popover(PopoverKind::None);
                let _ = self.overlays.take_context_menu();
                self.pending_delete_workspace = None;
                self.icon_picker_workspace = None;
                self.pending_stop_server_confirm = false;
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
                self.pending_delete_workspace = None;
                self.icon_picker_workspace = None;
                let (cols, rows, cw, ch) = self.compute_grid_for_banner(false);
                let used_icons: Vec<&str> =
                    self.workspaces.iter().map(|w| w.icon.as_str()).collect();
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
                    custom_title: None,
                    initial_command: None,
                }) {
                    eff.outbound.push(f);
                }
                self.mark_dirty();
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
                    self.pending_stop_server_confirm = false;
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
        }
        eff
    }

    /// Single-lock key dispatch combining shortcut recording, text-field capture, modal/menu
    /// routing, configured keybindings, and optional raw PTY key encoding.
    pub fn handle_key_down(&mut self, input: KeyDownInput) -> (KeyOutcome, ViewEffects) {
        self.handle_key_down_at(input, Instant::now())
    }

    /// Deterministic-clock variant of [`Self::handle_key_down`].
    pub fn handle_key_down_at(
        &mut self,
        input: KeyDownInput,
        now: Instant,
    ) -> (KeyOutcome, ViewEffects) {
        let mut eff = ViewEffects::default();
        self.is_macos = input.is_macos;
        let mods = input.mods;
        let key = input.key;
        let is_macos = input.is_macos;

        // 1. Shortcut recorder captures ALL keystrokes.
        if let ActiveModal::Settings {
            recording_action: Some(rec_action),
            ..
        } = *self.overlays.modal()
        {
            if key == KeyCode::Escape {
                if let ActiveModal::Settings {
                    recording_action, ..
                } = self.overlays.modal_mut()
                {
                    *recording_action = None;
                    self.mark_dirty();
                }
                return (KeyOutcome::Consumed, eff);
            }
            if (key == KeyCode::Backspace || key == KeyCode::Delete) && mods.is_empty() {
                if let ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    ..
                } = self.overlays.modal_mut()
                {
                    *recording_action = None;
                    *pending_conflict = None;
                }
                self.prepare_config_commit(
                    &[ConfigPatch::Keybinding(rec_action, None)],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
                return (KeyOutcome::Consumed, eff);
            }
            let candidate = KeyBinding::new(mods, key);
            if let Some(conflict) = self
                .local_config
                .keybindings
                .find_conflict(rec_action, candidate)
            {
                if let ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    ..
                } = self.overlays.modal_mut()
                {
                    *recording_action = None;
                    *pending_conflict = Some((rec_action, conflict, candidate));
                    self.mark_dirty();
                }
            } else {
                if let ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    ..
                } = self.overlays.modal_mut()
                {
                    *recording_action = None;
                    *pending_conflict = None;
                }
                self.prepare_config_commit(
                    &[ConfigPatch::Keybinding(rec_action, Some(candidate))],
                    ConfigCommitPostAction::None,
                    &mut eff,
                );
            }
            return (KeyOutcome::Consumed, eff);
        }

        // 2. Inline topbar tab rename or focused modal text field captures typing & shortcuts.
        if self.is_capturing_text_input() {
            if input.has_marked_text && !mods.super_key {
                return (KeyOutcome::TextInput, eff);
            }
            let is_altgr = !is_macos && mods.ctrl && mods.alt;
            let is_platform_paste = if is_macos {
                mods == KeyMods::SUPER && key == KeyCode::Char('v')
            } else {
                mods.ctrl && !mods.alt && !mods.super_key && key == KeyCode::Char('v')
            };
            let is_paste = is_platform_paste
                || self.local_config.keybindings.match_binding(mods, key)
                    == Some(KeyActionId::Paste);
            if is_paste {
                return (KeyOutcome::RequestPaste { text_only: true }, eff);
            }

            let is_platform_copy = if is_macos {
                mods == KeyMods::SUPER && key == KeyCode::Char('c')
            } else {
                mods.ctrl && !mods.alt && !mods.super_key && key == KeyCode::Char('c')
            };
            let is_copy = is_platform_copy
                || self.local_config.keybindings.match_binding(mods, key)
                    == Some(KeyActionId::Copy);
            if is_copy {
                if let Some(text) = self.copy_selection() {
                    eff.actions.push(ClientAction::CopyClipboard(text));
                }
                return (KeyOutcome::Consumed, eff);
            }

            let is_functional_or_ctrl = (!is_altgr && (mods.ctrl || mods.alt || mods.super_key))
                || matches!(
                    key,
                    KeyCode::Escape
                        | KeyCode::Enter
                        | KeyCode::Tab
                        | KeyCode::Backspace
                        | KeyCode::Delete
                        | KeyCode::ArrowLeft
                        | KeyCode::ArrowRight
                        | KeyCode::ArrowUp
                        | KeyCode::ArrowDown
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::PageUp
                        | KeyCode::PageDown
                );
            if !is_functional_or_ctrl {
                return (KeyOutcome::TextInput, eff);
            }

            if self.overlays.inline_tab_rename().is_some() {
                let res = self
                    .overlays.inline_tab_rename_mut()
                    .expect("checked some")
                    .field
                    .handle_key(mods, key, is_macos);
                match res {
                    TextFieldKeyResult::Submit => {
                        if let Some(inline) = self.overlays.take_inline_rename() {
                            let trimmed = inline.field.text.trim();
                            let custom_title = if trimmed.is_empty() {
                                None
                            } else {
                                Some(trimmed.to_string())
                            };
                            if let Ok(f) = WireFrame::client_control(&ClientControl::RenameTab {
                                tab_id: inline.tab_id,
                                custom_title,
                            }) {
                                eff.outbound.push(f);
                            }
                            self.mark_dirty();
                        }
                    }
                    TextFieldKeyResult::Cancel => {
                        let _ = self.overlays.take_inline_rename();
                        self.mark_dirty();
                    }
                    TextFieldKeyResult::Copy(text) => {
                        eff.actions.push(ClientAction::CopyClipboard(text));
                        self.mark_dirty();
                    }
                    TextFieldKeyResult::Handled => {
                        self.mark_dirty();
                    }
                    TextFieldKeyResult::RequestPaste | TextFieldKeyResult::Ignored => {}
                }
                return (KeyOutcome::Consumed, eff);
            }

            self.handle_modal_key(mods, key, is_macos, now, &mut eff);
            return (KeyOutcome::Consumed, eff);
        }

        // 3. Open foreground modal captures ALL keystrokes (never leaks to PTY), while still
        //    allowing configured QuitGui / QuitStopServer chords and CloseTab on ConfirmCloseTab.
        if self.overlays.modal().is_open() {
            if input.has_marked_text && !mods.super_key {
                return (KeyOutcome::TextInput, eff);
            }
            if !matches!(
                *self.overlays.modal(),
                ActiveModal::Settings {
                    recording_action: Some(_),
                    ..
                } | ActiveModal::ConfirmQuit { .. }
                    | ActiveModal::ConfirmQuitStopServer
            ) {
                match self.local_config.keybindings.match_binding(mods, key) {
                    Some(KeyActionId::QuitGui) => {
                        eff.merge(self.execute_at(WindowCommand::QuitGui, now));
                        return (KeyOutcome::Consumed, eff);
                    }
                    Some(KeyActionId::QuitStopServer) => {
                        eff.merge(self.execute_at(WindowCommand::QuitStopServer, now));
                        return (KeyOutcome::Consumed, eff);
                    }
                    Some(KeyActionId::CloseTab) => {
                        if let ActiveModal::ConfirmCloseTab { tab_id, .. } = self.overlays.modal() {
                            let tid = tab_id.clone();
                            self.apply_modal_action(ModalAction::CloseTabConfirm(tid), now, &mut eff);
                            return (KeyOutcome::Consumed, eff);
                        }
                    }
                    _ => {}
                }
            }
            self.handle_modal_key(mods, key, is_macos, now, &mut eff);
            return (KeyOutcome::Consumed, eff);
        }

        // 4. Open context menu (terminal selection or topbar tab).
        if self.overlays.context_menu().is_some() {
            if input.has_marked_text && !mods.super_key {
                return (KeyOutcome::TextInput, eff);
            }
            self.handle_context_menu_key(key, now, &mut eff);
            return (KeyOutcome::Consumed, eff);
        }

        // 5. Open popover keyboard handling (SshHosts full nav + Escape closes any popover).
        if self.overlays.popover() == PopoverKind::SshHosts {
            if self.local_config.keybindings.match_binding(mods, key)
                == Some(KeyActionId::OpenSshMenu)
            {
                self.overlays.set_popover(PopoverKind::None);
                self.new_tab_press = None;
                self.mark_dirty();
                return (KeyOutcome::Consumed, eff);
            }
            match key {
                KeyCode::Escape => {
                    self.overlays.set_popover(PopoverKind::None);
                    self.new_tab_press = None;
                    self.mark_dirty();
                    return (KeyOutcome::Consumed, eff);
                }
                KeyCode::ArrowDown => {
                    self.move_ssh_popover_selection(1);
                    return (KeyOutcome::Consumed, eff);
                }
                KeyCode::ArrowUp => {
                    self.move_ssh_popover_selection(-1);
                    return (KeyOutcome::Consumed, eff);
                }
                KeyCode::Enter => {
                    let sel = self.ssh_popover_selected_index;
                    let action = if sel < self.effective_ssh_hosts().len() {
                        PopoverAction::ConnectSshHost(sel)
                    } else {
                        PopoverAction::OpenSshSettings
                    };
                    self.apply_popover_action(action, now, &mut eff);
                    return (KeyOutcome::Consumed, eff);
                }
                _ => {}
            }
        }
        if self.overlays.popover() != PopoverKind::None && key == KeyCode::Escape {
            self.overlays.set_popover(PopoverKind::None);
            self.icon_picker_workspace = None;
            self.pending_delete_workspace = None;
            self.mark_dirty();
            return (KeyOutcome::Consumed, eff);
        }

        // 6. Global configurable keybindings (27 actions) routed through CommandRouter.
        if !input.has_marked_text
            && let Some(action) = self.local_config.keybindings.match_binding(mods, key)
        {
            if action == KeyActionId::Paste {
                return (KeyOutcome::RequestPaste { text_only: false }, eff);
            }
            if action == KeyActionId::Copy {
                if let Some(text) = self.copy_selection() {
                    eff.actions.push(ClientAction::CopyClipboard(text));
                    return (KeyOutcome::Consumed, eff);
                }
                let bare_sigint = mods == KeyMods::CTRL && key == KeyCode::Char('c');
                if bare_sigint {
                    if let Some(ki) = input.key_input {
                        if let Some(frame) = self.encode_key_at(ki, now) {
                            eff.outbound.push(frame);
                        }
                        return (KeyOutcome::Consumed, eff);
                    }
                    return (KeyOutcome::PassThrough, eff);
                }
                return (KeyOutcome::Consumed, eff);
            }
            if let Some(cmd) = CommandRouter::from_key_action(action) {
                eff.merge(self.execute_at(cmd, now));
                return (KeyOutcome::Consumed, eff);
            }
        }

        // 7. Unmatched terminal key: encode immediately if caller supplied `key_input`.
        if !input.has_marked_text
            && let Some(ki) = input.key_input
        {
            if let Some(frame) = self.encode_key_at(ki, now) {
                eff.outbound.push(frame);
            }
            return (KeyOutcome::Consumed, eff);
        }

        (KeyOutcome::PassThrough, eff)
    }

    /// Commits text into the active inline tab rename or focused modal text field.
    pub fn handle_text_commit(&mut self, text: &str) -> bool {
        if self.is_recording_shortcut() {
            return true;
        }
        if let Some(inline) = self.overlays.inline_tab_rename_mut() {
            inline.field.commit_text(text);
            self.mark_dirty();
            return true;
        }
        if let Some(field) = self.overlays.modal_mut().focused_text_field_mut() {
            field.commit_text(text);
            self.mark_dirty();
            return true;
        }
        self.overlays.modal().is_open() || self.overlays.context_menu().is_some()
    }

    /// Updates active IME preedit text on the focused field or terminal.
    pub fn handle_text_preedit(&mut self, preedit: &str) -> bool {
        if self.is_recording_shortcut() {
            return true;
        }
        if let Some(inline) = self.overlays.inline_tab_rename_mut() {
            inline.field.set_preedit(preedit);
            self.mark_dirty();
            return true;
        }
        if let Some(field) = self.overlays.modal_mut().focused_text_field_mut() {
            field.set_preedit(preedit);
            self.mark_dirty();
            return true;
        }
        if self.overlays.modal().is_open() || self.overlays.context_menu().is_some() {
            return true;
        }
        self.set_terminal_ime_active(!preedit.is_empty());
        false
    }

    /// Clears active IME preedit without mutating text.
    pub fn clear_text_preedit(&mut self) -> bool {
        if let Some(inline) = self.overlays.inline_tab_rename_mut() {
            if inline.field.clear_preedit() {
                self.mark_dirty();
            }
            return true;
        }
        if let Some(field) = self.overlays.modal_mut().focused_text_field_mut() {
            if field.clear_preedit() {
                self.mark_dirty();
            }
            return true;
        }
        if self.overlays.modal().is_open() || self.overlays.context_menu().is_some() {
            return true;
        }
        self.set_terminal_ime_active(false);
        false
    }

    /// Routes pasted clipboard text into the focused UI field or suppresses PTY leakage.
    pub fn handle_paste_text(&mut self, text: &str) -> bool {
        if self.is_recording_shortcut() {
            return true;
        }
        if let Some(inline) = self.overlays.inline_tab_rename_mut() {
            if inline.field.paste(text) {
                self.mark_dirty();
            }
            return true;
        }
        if let Some(field) = self.overlays.modal_mut().focused_text_field_mut() {
            if field.paste(text) {
                self.mark_dirty();
            }
            return true;
        }
        self.overlays.modal().is_open() || self.overlays.context_menu().is_some()
    }

    /// Returns selected text from the focused UI text field (never exposing masked passwords)
    /// or the active terminal selection when no modal is open.
    pub fn handle_copy_request(&self) -> Option<String> {
        if self.is_recording_shortcut() {
            return None;
        }
        if let Some(inline) = self.overlays.inline_tab_rename() {
            return inline.field.copy();
        }
        if let Some(field) = self.overlays.modal().focused_text_field() {
            return field.copy();
        }
        if self.overlays.modal().is_open() {
            return None;
        }
        self.copy_selection()
    }

    /// Reconciles an off-lock [`RuntimeOp::CommitConfig`] write result.
    /// Never emits `ClientAction::ConfigChanged` or mutates config on failure.
    pub fn complete_config_commit(
        &mut self,
        commit: ConfigCommit,
        result: Result<(), ConfigWriteError>,
    ) -> ViewEffects {
        let mut eff = ViewEffects::default();
        if let Err(err) = result {
            let lang = self.resolved_language();
            let err_str = err.to_string();
            let msg = tf(
                lang,
                StrKey::RuntimeConfigSaveFailed,
                &[("detail", err_str.as_str())],
            );
            set_settings_notice(self, msg);
            return eff;
        }

        if !commit.local_patches.is_empty() {
            self.status_message = None;
            let mut cfg = self.local_config.clone();
            let updated_scrollback = commit
                .local_patches
                .iter()
                .any(|p| matches!(p, ConfigPatch::ScrollbackMaxBytes(_)));
            for patch in &commit.local_patches {
                apply_config_patch_in_memory(&mut cfg, patch.clone(), self.is_macos);
            }
            self.update_local_config(cfg.clone());
            if updated_scrollback
                && let ActiveModal::Settings { fields, .. } = self.overlays.modal_mut()
            {
                fields.scrollback_mb_initial = fields.scrollback_mb.text.clone();
            }
            eff.actions.push(ClientAction::ConfigChanged(cfg));
        }

        if !commit.remote_patches.is_empty() {
            self.apply_validated_remote_patches(&commit.remote_patches, &mut eff);
        }

        self.apply_commit_post_action(commit.post_action, &mut eff);
        self.mark_dirty();
        eff
    }

    /// Reconciles an off-lock [`RuntimeOp::CopyFixedUrl`] result.
    pub fn apply_fixed_url_result(&mut self, res: FixedUrlResult) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        match res {
            FixedUrlResult::Ok(url) => {
                eff.actions.push(ClientAction::CopyClipboard(url));
                set_settings_notice(self, t(lang, StrKey::RuntimeCopiedFixedUrl));
            }
            FixedUrlResult::Err(detail) => {
                set_settings_notice(
                    self,
                    tf(
                        lang,
                        StrKey::RuntimeFixedUrlError,
                        &[("detail", detail.as_str())],
                    ),
                );
            }
        }
        eff
    }

    /// Reconciles an off-lock [`RuntimeOp::LoadRememberedRemoteUrl`] result if the
    /// `RemoteLogin` modal is still open with an empty URL field.
    pub fn apply_remembered_remote_url(&mut self, url: Option<String>) -> ViewEffects {
        let eff = ViewEffects::default();
        if let Some(saved) = url
            && !saved.is_empty()
            && let ActiveModal::RemoteLogin { url_field, .. } = self.overlays.modal_mut()
            && url_field.text.is_empty()
        {
            url_field.set_text(&saved);
            self.mark_dirty();
        }
        eff
    }

    fn apply_commit_post_action(
        &mut self,
        post_action: ConfigCommitPostAction,
        eff: &mut ViewEffects,
    ) {
        let lang = self.resolved_language();
        match post_action {
            ConfigCommitPostAction::None => {}
            ConfigCommitPostAction::LanguageChanged => {
                if let ActiveModal::Settings { fields, .. } = self.overlays.modal_mut() {
                    fields.refresh_placeholders(lang);
                }
                eff.actions.push(ClientAction::RebuildNativeMenus);
            }
            ConfigCommitPostAction::SetPasswordFieldAndNotice { password, notice } => {
                if let ActiveModal::Settings { fields, .. } = self.overlays.modal_mut() {
                    fields.remote_password.set_text(&password);
                }
                set_settings_notice(self, t(lang, notice));
            }
            ConfigCommitPostAction::Notice(msg) => {
                set_settings_notice(self, msg);
            }
            ConfigCommitPostAction::ResetSshForm { notice } => {
                if let ActiveModal::Settings { fields, .. } = self.overlays.modal_mut() {
                    fields.reset_ssh_form(lang);
                }
                if let Some(msg) = notice {
                    set_settings_notice(self, msg);
                }
            }
            ConfigCommitPostAction::AdjustSshEditIndexAfterDelete {
                deleted_idx,
                notice,
            } => {
                if let ActiveModal::Settings { fields, .. } = self.overlays.modal_mut()
                    && let Some(edit_idx) = fields.editing_ssh_index
                {
                    if edit_idx == deleted_idx {
                        fields.reset_ssh_form(lang);
                    } else if edit_idx > deleted_idx {
                        fields.editing_ssh_index = Some(edit_idx - 1);
                    }
                }
                set_settings_notice(self, t(lang, notice));
            }
        }
    }

    fn apply_validated_remote_patches(
        &mut self,
        validated_remote: &[ValidatedHostConfigPatch],
        eff: &mut ViewEffects,
    ) {
        let wire_patches: Vec<RemoteHostConfigPatch> = validated_remote
            .iter()
            .cloned()
            .map(ValidatedHostConfigPatch::into_wire_patch)
            .collect();
        let updated_scrollback = wire_patches
            .iter()
            .any(|p| matches!(p, RemoteHostConfigPatch::ScrollbackMaxBytes(_)));
        self.apply_remote_host_config_patches(validated_remote);
        if updated_scrollback
            && let ActiveModal::Settings { fields, .. } = self.overlays.modal_mut()
        {
            fields.scrollback_mb_initial = fields.scrollback_mb.text.clone();
        }
        if let Ok(frame) = WireFrame::client_control(&ClientControl::UpdateHostConfig {
            patches: wire_patches,
        }) {
            eff.outbound.push(frame);
        }
    }

    pub(crate) fn prepare_config_commit(
        &mut self,
        patches: &[ConfigPatch],
        post_action: ConfigCommitPostAction,
        eff: &mut ViewEffects,
    ) -> bool {
        if !self.is_remote {
            let mut normalized = Vec::with_capacity(patches.len());
            for patch in patches {
                if let Some(rp) = RemoteHostConfigPatch::from_config_patch(patch) {
                    match rp.validate() {
                        Ok(valid) => normalized.push(valid.into_config_patch()),
                        Err(err) => {
                            let lang = self.resolved_language();
                            let err_str = err.to_string();
                            let msg = tf(
                                lang,
                                StrKey::RuntimeConfigSaveFailed,
                                &[("detail", err_str.as_str())],
                            );
                            set_settings_notice(self, msg);
                            return false;
                        }
                    }
                } else {
                    normalized.push(patch.clone());
                }
            }
            eff.runtime_ops.push(RuntimeOp::CommitConfig(ConfigCommit {
                base_config: self.local_config.clone(),
                local_patches: normalized,
                remote_patches: Vec::new(),
                post_action,
            }));
            return true;
        }

        let mut local_patches = Vec::new();
        let mut remote_patches = Vec::new();
        for patch in patches {
            if let Some(rp) = RemoteHostConfigPatch::from_config_patch(patch) {
                remote_patches.push(rp);
            } else {
                local_patches.push(patch.clone());
            }
        }

        let validated_remote = match RemoteHostConfigPatch::validate_batch(remote_patches) {
            Ok(v) => v,
            Err(err) => {
                set_settings_notice(self, format!("invalid_config: {err}"));
                return false;
            }
        };

        if !local_patches.is_empty() {
            eff.runtime_ops.push(RuntimeOp::CommitConfig(ConfigCommit {
                base_config: self.local_config.clone(),
                local_patches,
                remote_patches: validated_remote,
                post_action,
            }));
            return true;
        }

        if !validated_remote.is_empty() {
            self.apply_validated_remote_patches(&validated_remote, eff);
        }
        self.apply_commit_post_action(post_action, eff);
        self.mark_dirty();
        true
    }

    fn dismiss_modal_if_allowed(&mut self, allow_dangerous_cancel: bool, eff: &mut ViewEffects) {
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

    fn request_close_tab(&mut self, tab_id: TabId, eff: &mut ViewEffects) {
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

    fn handle_context_menu_key(&mut self, key: KeyCode, now: Instant, eff: &mut ViewEffects) {
        let menu_kind = self
            .overlays.context_menu()
            .as_ref()
            .map(|m| m.kind.clone())
            .unwrap_or_default();
        match menu_kind {
            ContextMenuKind::Selection => match key {
                KeyCode::Escape => {
                    let _ = self.overlays.take_context_menu();
                    self.mark_dirty();
                }
                KeyCode::ArrowUp | KeyCode::ArrowDown => {
                    if let Some(menu) = self.overlays.context_menu_mut() {
                        menu.hovered_idx = match menu.hovered_idx {
                            Some(0) => Some(1),
                            _ => Some(0),
                        };
                        self.mark_dirty();
                    }
                }
                KeyCode::Enter => {
                    let idx = self
                        .overlays.context_menu()
                        .as_ref()
                        .and_then(|m| m.hovered_idx)
                        .unwrap_or(0);
                    let menu = self.overlays.take_context_menu().expect("checked some");
                    if idx == 0 {
                        if !menu.selected_text.is_empty() {
                            eff.actions
                                .push(ClientAction::CopyClipboard(menu.selected_text));
                        }
                    } else if let Some(url) = build_search_url(
                        &self.local_config.content.search_url_template,
                        &menu.selected_text,
                    ) {
                        eff.actions.push(ClientAction::OpenExternalUrl(url));
                    } else {
                        let lang = self.resolved_language();
                        self.replace_active_modal(
                            ActiveModal::Notice {
                                title: t(lang, StrKey::RuntimeInvalidSearchUrlTitle).to_string(),
                                message: t(lang, StrKey::RuntimeInvalidSearchUrlShortBody)
                                    .to_string(),
                            },
                            eff,
                        );
                    }
                    self.mark_dirty();
                }
                _ => {
                    let _ = self.overlays.take_context_menu();
                    self.mark_dirty();
                }
            },
            ContextMenuKind::Tab {
                tab_id,
                source_workspace_id,
            } => {
                let enabled_ws_indices: Vec<usize> = self
                    .workspaces
                    .iter()
                    .enumerate()
                    .filter_map(|(i, ws)| (ws.id != source_workspace_id).then_some(i))
                    .collect();
                match key {
                    KeyCode::Escape => {
                        let _ = self.overlays.take_context_menu();
                        self.mark_dirty();
                    }
                    KeyCode::ArrowUp | KeyCode::ArrowDown => {
                        let step: isize = if key == KeyCode::ArrowDown { 1 } else { -1 };
                        if let Some(menu) = self.overlays.context_menu_mut() {
                            if menu.submenu_open && menu.submenu_hovered_idx.is_some() {
                                if !enabled_ws_indices.is_empty() {
                                    let cur_pos = menu
                                        .submenu_hovered_idx
                                        .and_then(|idx| {
                                            enabled_ws_indices.iter().position(|&e| e == idx)
                                        })
                                        .unwrap_or(0);
                                    let len = enabled_ws_indices.len() as isize;
                                    let next_pos =
                                        ((cur_pos as isize + step).rem_euclid(len)) as usize;
                                    menu.submenu_hovered_idx = Some(enabled_ws_indices[next_pos]);
                                }
                            } else {
                                let next = match menu.hovered_idx {
                                    Some(i) => ((i as isize + step).rem_euclid(3)) as usize,
                                    None => {
                                        if step > 0 {
                                            0
                                        } else {
                                            2
                                        }
                                    }
                                };
                                menu.hovered_idx = Some(next);
                                if next != 2 {
                                    menu.submenu_open = false;
                                    menu.submenu_hovered_idx = None;
                                }
                            }
                            self.mark_dirty();
                        }
                    }
                    KeyCode::ArrowRight => {
                        if let Some(menu) = self.overlays.context_menu_mut() {
                            menu.hovered_idx = Some(2);
                            menu.submenu_open = true;
                            menu.submenu_hovered_idx = enabled_ws_indices.first().copied();
                            self.mark_dirty();
                        }
                    }
                    KeyCode::ArrowLeft => {
                        if let Some(menu) = self.overlays.context_menu_mut()
                            && menu.submenu_open
                        {
                            menu.submenu_open = false;
                            menu.submenu_hovered_idx = None;
                            menu.hovered_idx = Some(2);
                            self.mark_dirty();
                        }
                    }
                    KeyCode::Enter => {
                        let sub_choice = self
                            .overlays.context_menu()
                            .as_ref()
                            .filter(|m| m.submenu_open)
                            .and_then(|m| m.submenu_hovered_idx);
                        let main_idx = self
                            .overlays.context_menu()
                            .as_ref()
                            .and_then(|m| m.hovered_idx)
                            .unwrap_or(0);
                        if let Some(ws_idx) = sub_choice {
                            let _ = self.overlays.take_context_menu();
                            if let Some(ws) = self.workspaces.get(ws_idx)
                                && ws.id != source_workspace_id
                                && let Ok(f) = WireFrame::client_control(
                                    &ClientControl::MoveTabToWorkspace {
                                        tab_id,
                                        target_workspace_id: ws.id.clone(),
                                    },
                                )
                            {
                                eff.outbound.push(f);
                            }
                            self.mark_dirty();
                        } else if main_idx == 2 {
                            if let Some(menu) = self.overlays.context_menu_mut() {
                                menu.submenu_open = true;
                                menu.submenu_hovered_idx = enabled_ws_indices.first().copied();
                                self.mark_dirty();
                            }
                        } else {
                            let _ = self.overlays.take_context_menu();
                            if main_idx == 0 {
                                eff.merge(
                                    self.execute_at(
                                        CommandRouter::from_context_menu_tab_new(tab_id),
                                        now,
                                    ),
                                );
                            } else {
                                let _ = self.begin_inline_tab_rename(&tab_id);
                            }
                            self.mark_dirty();
                        }
                    }
                    _ => {
                        let _ = self.overlays.take_context_menu();
                        self.mark_dirty();
                    }
                }
            }
        }
    }

    fn handle_modal_key(
        &mut self,
        mods: KeyMods,
        key: KeyCode,
        is_macos: bool,
        now: Instant,
        eff: &mut ViewEffects,
    ) {
        let is_remote = self.is_remote;
        if key == KeyCode::Tab
            && let ActiveModal::Settings {
                category, fields, ..
            } = self.overlays.modal_mut()
        {
            fields.cycle_focus(*category, is_remote);
            self.mark_dirty();
            return;
        }

        if let Some(field) = self.overlays.modal_mut().focused_text_field_mut() {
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

    fn apply_modal_action(&mut self, action: ModalAction, now: Instant, eff: &mut ViewEffects) {
        if crate::settings_panes::dispatch_settings_action(self, &action, now, eff) {
            return;
        }
        match action {
            ModalAction::Close | ModalAction::DismissNotice => {
                self.dismiss_modal_if_allowed(true, eff);
            }
            ModalAction::SelectSettingsCategory(cat) => {
                let mut switched_to_remote = false;
                if let ActiveModal::Settings {
                    category,
                    scroll_y,
                    recording_action,
                    pending_conflict,
                    fields,
                    confirm_clear_history,
                    confirm_stop_server,
                    ..
                } = self.overlays.modal_mut()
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
                if let ActiveModal::Settings {
                    fields,
                    recording_action,
                    ..
                } = self.overlays.modal_mut()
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
                if let ActiveModal::RemoteLogin { url_field, .. } = self.overlays.modal_mut() {
                    url_field.toggle_reveal();
                    self.mark_dirty();
                }
            }
            ModalAction::ToggleRememberRemoteLogin => {
                if let ActiveModal::RemoteLogin { remember, .. } = self.overlays.modal_mut() {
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
                let submitted = if let ActiveModal::RemoteLogin {
                    url_field,
                    remember,
                    error_message,
                    return_to,
                } = self.overlays.modal_mut()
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
                if let ActiveModal::ThemeBrowser { search_focused, .. } = self.overlays.modal_mut() {
                    *search_focused = true;
                    self.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserSetFilter(f) => {
                if let ActiveModal::ThemeBrowser {
                    filter, scroll_y, ..
                } = self.overlays.modal_mut()
                {
                    *filter = f;
                    *scroll_y = 0.0;
                    self.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserShowMore => {
                if let ActiveModal::ThemeBrowser { show_more, .. } = self.overlays.modal_mut() {
                    *show_more = true;
                    self.mark_dirty();
                }
            }
            ModalAction::ThemeBrowserSelectPreview(name) => {
                let spec_opt = if let ActiveModal::ThemeBrowser {
                    preview_theme,
                    search_focused,
                    ..
                } = self.overlays.modal_mut()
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
                if let ActiveModal::FontBrowser { search_focused, .. } = self.overlays.modal_mut() {
                    *search_focused = true;
                    self.mark_dirty();
                }
            }
            ModalAction::FontBrowserSelectPreview(font_name) => {
                let target_opt = if let ActiveModal::FontBrowser {
                    target,
                    preview_font,
                    search_focused,
                    ..
                } = self.overlays.modal_mut()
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
            ModalAction::CloseTabCancel => {
                self.replace_active_modal(ActiveModal::None, eff);
            }
            _ => {}
        }
    }

    fn apply_popover_action(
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
                self.pending_delete_workspace = None;
                self.icon_picker_workspace = None;
                self.overlays.set_popover(PopoverKind::None);
                if let Ok(f) =
                    WireFrame::client_control(&ClientControl::DeleteWorkspace { workspace_id: ws_id })
                {
                    eff.outbound.push(f);
                }
                self.mark_dirty();
            }
            PopoverAction::DeleteWorkspaceCancel => {
                self.pending_delete_workspace = None;
                self.mark_dirty();
            }
            PopoverAction::StopServerRequest => {
                if !self.is_remote {
                    self.pending_stop_server_confirm = true;
                    self.mark_dirty();
                }
            }
            PopoverAction::StopServerCancel => {
                self.pending_stop_server_confirm = false;
                self.mark_dirty();
            }
            PopoverAction::ConnectSshHost(idx) => {
                self.overlays.set_popover(PopoverKind::None);
                self.new_tab_press = None;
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

    pub(crate) fn save_ssh_host_from_modal(&mut self, eff: &mut ViewEffects) {
        let lang = self.resolved_language();
        let (title_raw, cmd_raw, edit_idx) =
            if let ActiveModal::Settings { fields, .. } = self.overlays.modal() {
                (
                    fields.ssh_host_title.text.clone(),
                    fields.ssh_host_command.text.clone(),
                    fields.editing_ssh_index,
                )
            } else {
                return;
            };
        match validate_and_normalize_ssh_host(&title_raw, &cmd_raw) {
            Ok(host) => {
                let mut next_hosts = self.effective_ssh_hosts().to_vec();
                if let Some(idx) = edit_idx
                    && idx < next_hosts.len()
                {
                    next_hosts[idx] = host;
                } else {
                    next_hosts.push(host);
                }
                self.prepare_config_commit(
                    &[ConfigPatch::SshHosts(next_hosts)],
                    ConfigCommitPostAction::ResetSshForm {
                        notice: Some(t(lang, StrKey::SettingsSshSavedNotice).to_string()),
                    },
                    eff,
                );
            }
            Err(err) => {
                let msg = ssh_validation_error_msg(lang, err);
                if let ActiveModal::Settings {
                    fields,
                    save_feedback,
                    ..
                } = self.overlays.modal_mut()
                {
                    if title_raw.trim().is_empty() {
                        fields.ssh_host_title.set_error(Some(msg.to_string()));
                    } else {
                        fields.ssh_host_title.set_error(None);
                    }
                    if cmd_raw.trim().is_empty() {
                        fields.ssh_host_command.set_error(Some(msg.to_string()));
                    } else {
                        fields.ssh_host_command.set_error(None);
                    }
                    *save_feedback = Some(msg.to_string());
                }
                self.mark_dirty();
            }
        }
    }

    fn commit_settings_fields(&mut self, eff: &mut ViewEffects) {
        let is_remote = self.is_remote;
        let lang = self.resolved_language();
        let current_cfg = self.effective_config();

        let mut ssh_patch: Option<ConfigPatch> = None;
        let mut reset_ssh_after = false;
        if let ActiveModal::Settings {
            category: SettingsCategory::Ssh,
            fields,
            save_feedback,
            ..
        } = self.overlays.modal_mut()
        {
            let title_non_empty = !fields.ssh_host_title.text.trim().is_empty();
            let cmd_non_empty = !fields.ssh_host_command.text.trim().is_empty();
            if title_non_empty || cmd_non_empty {
                match validate_and_normalize_ssh_host(
                    &fields.ssh_host_title.text,
                    &fields.ssh_host_command.text,
                ) {
                    Ok(host) => {
                        let mut next_hosts = current_cfg.ssh_hosts.clone();
                        if let Some(idx) = fields.editing_ssh_index
                            && idx < next_hosts.len()
                        {
                            next_hosts[idx] = host;
                        } else {
                            next_hosts.push(host);
                        }
                        fields.ssh_host_title.set_error(None);
                        fields.ssh_host_command.set_error(None);
                        ssh_patch = Some(ConfigPatch::SshHosts(next_hosts));
                        reset_ssh_after = true;
                    }
                    Err(err) => {
                        let msg = ssh_validation_error_msg(lang, err);
                        if !title_non_empty {
                            fields.ssh_host_title.set_error(Some(msg.to_string()));
                        } else {
                            fields.ssh_host_title.set_error(None);
                        }
                        if !cmd_non_empty {
                            fields.ssh_host_command.set_error(Some(msg.to_string()));
                        } else {
                            fields.ssh_host_command.set_error(None);
                        }
                        *save_feedback = Some(msg.to_string());
                        self.mark_dirty();
                        return;
                    }
                }
            } else {
                fields.ssh_host_title.set_error(None);
                fields.ssh_host_command.set_error(None);
            }
        }

        let validation = if let ActiveModal::Settings {
            fields,
            save_feedback,
            ..
        } = self.overlays.modal_mut()
        {
            let mut auto_pw_notice = false;
            if !is_remote && current_cfg.remote.enabled && fields.remote_password.text.is_empty() {
                match generate_remote_password() {
                    Ok(generated) => {
                        fields.remote_password.set_text(&generated);
                        auto_pw_notice = true;
                    }
                    Err(err) => {
                        let detail = err.to_string();
                        *save_feedback = Some(tf(
                            lang,
                            StrKey::RuntimeFailedGeneratePassword,
                            &[("detail", detail.as_str())],
                        ));
                        self.mark_dirty();
                        return;
                    }
                }
            }
            match fields.validate_and_collect_patches(&current_cfg, is_remote) {
                Ok(mut patches) => {
                    if let Some(sp) = ssh_patch {
                        patches.push(sp);
                    }
                    let notice = if auto_pw_notice {
                        t(lang, StrKey::RuntimeSavedGeneratedPw).to_string()
                    } else if reset_ssh_after {
                        t(lang, StrKey::SettingsSshSavedNotice).to_string()
                    } else {
                        t(lang, StrKey::CommonSaved).to_string()
                    };
                    Ok((patches, notice))
                }
                Err(err) => {
                    *save_feedback = Some(tf(
                        lang,
                        StrKey::CommonErrorWithDetail,
                        &[("detail", err.as_str())],
                    ));
                    Err(())
                }
            }
        } else {
            return;
        };

        match validation {
            Ok((patches, notice)) => {
                let post_action = if reset_ssh_after {
                    ConfigCommitPostAction::ResetSshForm {
                        notice: Some(notice),
                    }
                } else {
                    ConfigCommitPostAction::Notice(notice)
                };
                self.prepare_config_commit(&patches, post_action, eff);
            }
            Err(()) => {
                self.mark_dirty();
            }
        }
    }
}

fn ssh_validation_error_msg(lang: dorat_core::i18n::Language, err: SshHostValidationError) -> &'static str {
    match err {
        SshHostValidationError::Empty => t(lang, StrKey::SettingsSshValidationEmpty),
        SshHostValidationError::InvalidChars => t(lang, StrKey::SettingsSshValidationInvalidChars),
        SshHostValidationError::TooLong => t(lang, StrKey::SettingsSshValidationTooLong),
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

pub(crate) fn set_settings_notice(view: &mut WindowSessionView, msg: impl Into<String>) {
    let text = msg.into();
    view.status_message = Some(text.clone());
    if let ActiveModal::Settings { save_feedback, .. } = view.overlays.modal_mut() {
        *save_feedback = Some(text);
    }
    view.mark_dirty();
}

pub(crate) fn apply_config_patch_in_memory(cfg: &mut Config, patch: ConfigPatch, is_macos: bool) {
    match patch {
        ConfigPatch::Language(pref) => cfg.language = pref,
        ConfigPatch::Theme(t) => cfg.theme = t,
        ConfigPatch::FontFamily(f) => cfg.font_family = f,
        ConfigPatch::FontSize(sz) => cfg.font_size = sz.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE),
        ConfigPatch::UiFontFamily(f) => cfg.ui_font_family = f,
        ConfigPatch::UiFontSize(sz) => {
            cfg.ui_font_size = if sz.is_finite() {
                sz.clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE)
            } else {
                DEFAULT_UI_FONT_SIZE
            };
        }
        ConfigPatch::Opacity(op) => cfg.opacity = op.clamp(MIN_OPACITY, MAX_OPACITY),
        ConfigPatch::MinimumContrast(v) => {
            cfg.minimum_contrast = if v.is_finite() {
                v.clamp(MIN_MINIMUM_CONTRAST, MAX_MINIMUM_CONTRAST)
            } else {
                DEFAULT_MINIMUM_CONTRAST
            };
        }
        ConfigPatch::ScrollbackMaxBytes(b) => {
            cfg.scrollback_max_bytes = b;
        }
        ConfigPatch::Shell(s) => cfg.shell = s,
        ConfigPatch::ConfirmCloseTab(m) => cfg.confirm_close_tab = m,
        ConfigPatch::PowerSavingMode(m) => cfg.power_saving_mode = m,
        ConfigPatch::CursorStyle(s) => cfg.cursor_style = s,
        ConfigPatch::CursorBlink(b) => cfg.cursor_blink = b,
        ConfigPatch::SmoothScroll(en) => cfg.smooth_scroll = en,
        ConfigPatch::HistoryEnabled(en) => cfg.history.enabled = en,
        ConfigPatch::HistoryEncryptScrollback(en) => cfg.history.encrypt_scrollback = en,
        ConfigPatch::HistoryScreenMaxLines(l) => {
            cfg.history.screen_max_lines = l;
        }
        ConfigPatch::HistoryShellMaxEntries(e) => {
            cfg.history.shell_max_entries = e;
        }
        ConfigPatch::AgentNotificationPolicy(p) => cfg.notifications.agent_policy = p,
        ConfigPatch::TaskNotificationPolicy(p) => cfg.notifications.task_policy = p,
        ConfigPatch::IncludePromptSummary(en) => cfg.notifications.include_prompt_summary = en,
        ConfigPatch::TaskDetectionEnabled(en) => cfg.tasks.enabled = en,
        ConfigPatch::TaskFamilyEnabled(fam, en) => cfg.tasks.set_family_enabled(fam, en),
        ConfigPatch::SearchUrlTemplate(t) => cfg.content.search_url_template = t,
        ConfigPatch::UrlClickMode(m) => cfg.content.url_click_mode = m,
        ConfigPatch::RemoteEnabled(en) => cfg.remote.enabled = en,
        ConfigPatch::RemotePassword(pw) => cfg.remote.password = pw,
        ConfigPatch::RemotePort(port) => cfg.remote.port = port.max(1),
        ConfigPatch::RemoteLocalEcho(en) => cfg.remote.local_echo = en,
        ConfigPatch::Keybinding(action, binding) => cfg.keybindings.set(action, binding),
        ConfigPatch::ResetAllKeybindings => cfg.keybindings.reset_all(is_macos),
        ConfigPatch::SshHosts(hosts) => cfg.ssh_hosts = hosts,
    }
}
