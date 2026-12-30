//! Self-drawn modals, macOS-style scrollable Settings window, dedicated Theme & Font
//! browsers, inline tab rename, and selection right-click context menu.
//!
//! All modal dimensions strictly clamp to:
//! `w = desired_w.min((win_w - 24.0).max(0.0))`
//! `h = desired_h.min((win_h - 24.0).max(0.0))`
//! guaranteeing safe layout even at 6pt minimum `80×25` windows (`~296×221pt`).

mod context_menu;
mod dialog_layouts;
mod picker_layouts;
mod remote_layouts;
mod settings_layout;

pub use context_menu::{
    ContextMenuAction, ContextMenuItemLayout, ContextMenuKind, ContextMenuLayout, ContextMenuState,
};
pub(crate) use context_menu::compute_context_menu_layout;
pub use picker_layouts::filter_command_palette_actions;
pub use settings_layout::{SettingsCategory, SettingsFieldId, SettingsFields};
pub(crate) use settings_layout::push_labeled_field;

use std::borrow::Cow;
use std::path::PathBuf;
use std::time::Instant;

use dorat_core::Rgb;
use dorat_core::builtin_themes::{curated_builtin_theme_rank, is_curated_builtin_theme};
use dorat_core::config::{
    Config, ConfirmCloseTabMode, CursorBlinkMode, CursorStyleConfig, NotificationPolicy,
    PowerSavingMode, TaskFamily, UrlClickMode,
};
use dorat_core::i18n::{Language, LanguagePreference, StrKey, t};
use dorat_core::icons::UiIconId;
use dorat_core::keybindings::{KeyActionId, KeyBinding};
use dorat_core::power::PowerTier;
use dorat_core::protocol::{RemoteTunnelState, TunnelLogEntry, TunnelLogLevel, TunnelStage};
use dorat_core::theme::resolve_themes_batch;
use dorat_core::workspace::{CloseTabGuardInfo, TabId, WorkspaceId};

use crate::chrome::{HitTarget, RectF, UiMetrics};
use crate::render_scene::UiFontMetrics;
use crate::text_field::TextFieldState;
use crate::transport::RemoteConnectStage;

use dialog_layouts::{
    build_confirm_close_other_tabs_modal, build_confirm_close_tab_modal,
    build_confirm_delete_workspace_modal, build_confirm_quit_modal,
    build_confirm_quit_stop_server_modal, build_notice_modal, build_workspace_rename_modal,
};
use picker_layouts::{
    build_command_palette_modal, build_font_browser_modal, build_theme_browser_modal,
    build_workspace_icon_picker_modal,
};
use remote_layouts::{
    build_remote_connect_failed_modal, build_remote_connecting_modal, build_remote_login_modal,
    build_remote_server_stopped_modal,
};
use settings_layout::build_settings_modal;

/// Filter tabs inside `ThemeBrowser`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeFilter {
    #[default]
    All,
    Dark,
    Light,
}

/// Distinguishes whether [`ActiveModal::FontBrowser`] selects the terminal monospace font
/// or the independent UI chrome/modal font.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontBrowserTarget {
    #[default]
    Terminal,
    Ui,
}

/// Cached color swatch metadata for a discoverable theme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeSwatchPreview {
    pub name: String,
    pub is_dark: bool,
    /// `true` for the original 14 curated built-in themes and user custom themes on disk;
    /// `false` for the extended Ghostty catalog revealed after clicking "More".
    pub is_curated: bool,
    pub bg: Rgb,
    pub fg: Rgb,
    pub cursor: Rgb,
    pub ansi_8: [Rgb; 8],
}

/// Builds preview swatches for all discoverable themes using a single directory scan,
/// ordered with the 14 curated themes first, then user disk themes, then extended Ghostty themes.
pub fn build_theme_swatches(
    available_themes: &[String],
    extra_dirs: &[PathBuf],
) -> Vec<ThemeSwatchPreview> {
    let resolved = resolve_themes_batch(available_themes, extra_dirs);
    let mut indexed: Vec<(u8, usize, ThemeSwatchPreview)> = available_themes
        .iter()
        .zip(resolved)
        .map(|(name, (theme, is_disk))| {
            let mut ansi_8 = [Rgb::new(0, 0, 0); 8];
            ansi_8.copy_from_slice(&theme.palette[..8]);
            let curated_rank = curated_builtin_theme_rank(name);
            let is_curated = curated_rank.is_some() || is_disk;
            let (tier, rank) = if let Some(r) = curated_rank {
                (0u8, r)
            } else if is_disk {
                (1u8, usize::MAX)
            } else {
                (2u8, usize::MAX)
            };
            let swatch = ThemeSwatchPreview {
                name: name.clone(),
                is_dark: theme.is_dark(),
                is_curated: is_curated || is_curated_builtin_theme(&theme.name),
                bg: theme.background,
                fg: theme.foreground,
                cursor: theme.cursor_color.unwrap_or(theme.foreground),
                ansi_8,
            };
            (tier, rank, swatch)
        })
        .collect();

    indexed.sort_by(|(t1, r1, s1), (t2, r2, s2)| {
        t1.cmp(t2)
            .then_with(|| r1.cmp(r2))
            .then_with(|| {
                s1.name
                    .to_ascii_lowercase()
                    .cmp(&s2.name.to_ascii_lowercase())
            })
            .then_with(|| s1.name.cmp(&s2.name))
    });

    indexed.into_iter().map(|(_, _, sw)| sw).collect()
}

/// Structured reason why a remote session ended cleanly or had credentials revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteStopReason {
    /// Host stopped `dorat server` (`ServerShuttingDown { reason: "host_stopped" }`).
    HostStopped,
    /// Host turned off Remote Access (`ServerShuttingDown { reason: "remote_disabled" }`).
    RemoteDisabled,
    /// Host rotated remote password (WS Close `1008` or mid-session HTTP `401`/`403`).
    CredentialsRevoked,
}

/// Caller context that `RemoteLogin`'s `[Cancel]` / close button returns to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteLoginReturn {
    SettingsRemote,
    RemoteServerStopped,
    ConnectFailed,
}

/// Active self-drawn foreground modal replacing all OS dialogs (`NSAlert`, Win32 prompts).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ActiveModal {
    #[default]
    None,
    Settings {
        category: SettingsCategory,
        scroll_y: f32,
        recording_action: Option<KeyActionId>,
        pending_conflict: Option<(KeyActionId, KeyActionId, KeyBinding)>,
        fields: Box<SettingsFields>,
        confirm_clear_history: bool,
        confirm_stop_server: bool,
        save_feedback: Option<String>,
    },
    ThemeBrowser {
        search: TextFieldState,
        search_focused: bool,
        filter: ThemeFilter,
        show_more: bool,
        scroll_y: f32,
        original_theme: String,
        preview_theme: String,
        swatches: Vec<ThemeSwatchPreview>,
    },
    FontBrowser {
        target: FontBrowserTarget,
        search: TextFieldState,
        search_focused: bool,
        scroll_y: f32,
        available_fonts: Vec<String>,
        original_font: String,
        preview_font: String,
    },
    WorkspaceRename {
        workspace_id: WorkspaceId,
        field: TextFieldState,
    },
    WorkspaceIconPicker {
        workspace_id: WorkspaceId,
        workspace_name: String,
        current_icon: String,
        scroll_y: f32,
    },
    ConfirmDeleteWorkspace {
        workspace_id: WorkspaceId,
        workspace_name: String,
    },
    ConfirmCloseTab {
        tab_id: TabId,
        tab_title: String,
        guard: CloseTabGuardInfo,
    },
    ConfirmCloseOtherTabs {
        tab_ids: Vec<TabId>,
    },
    ConfirmQuit {
        deadline: Instant,
        remaining_secs: u8,
    },
    ConfirmQuitStopServer,
    Notice {
        title: String,
        message: String,
    },
    RemoteConnecting {
        host_display: String,
        stage: RemoteConnectStage,
        progress_pct: u8,
    },
    RemoteConnectFailed {
        host_display: String,
        summary: String,
        detail: String,
        retryable: bool,
        can_edit_url: bool,
        return_to: Option<RemoteLoginReturn>,
    },
    RemoteServerStopped {
        host_display: String,
        reason: RemoteStopReason,
    },
    RemoteLogin {
        url_field: TextFieldState,
        remember: bool,
        error_message: Option<String>,
        return_to: RemoteLoginReturn,
    },
    CommandPalette {
        field: TextFieldState,
        selected: usize,
        scroll_y: f32,
    },
}

/// Computes remaining whole seconds (`1..=255`, or `0` once expired) for a `ConfirmQuit` deadline.
pub fn confirm_quit_remaining_secs(deadline: Instant, now: Instant) -> u8 {
    let rem_ms = deadline.saturating_duration_since(now).as_millis();
    if rem_ms == 0 {
        0
    } else {
        rem_ms.div_ceil(1000).min(255) as u8
    }
}

impl ActiveModal {
    pub fn is_open(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub fn is_recording_shortcut(&self) -> bool {
        matches!(
            self,
            Self::Settings {
                recording_action: Some(_),
                ..
            }
        )
    }

    pub fn focused_text_field(&self) -> Option<&TextFieldState> {
        match self {
            Self::Settings { fields, .. } => fields.focused_field(),
            Self::ThemeBrowser {
                search,
                search_focused: true,
                ..
            } => Some(search),
            Self::FontBrowser {
                search,
                search_focused: true,
                ..
            } => Some(search),
            Self::WorkspaceRename { field, .. } => Some(field),
            Self::RemoteLogin { url_field, .. } => Some(url_field),
            Self::CommandPalette { field, .. } => Some(field),
            _ => None,
        }
    }

    pub fn focused_text_field_mut(&mut self) -> Option<&mut TextFieldState> {
        match self {
            Self::Settings { fields, .. } => fields.focused_field_mut(),
            Self::ThemeBrowser {
                search,
                search_focused: true,
                ..
            } => Some(search),
            Self::FontBrowser {
                search,
                search_focused: true,
                ..
            } => Some(search),
            Self::WorkspaceRename { field, .. } => Some(field),
            Self::RemoteLogin { url_field, .. } => Some(url_field),
            Self::CommandPalette { field, .. } => Some(field),
            _ => None,
        }
    }
}

/// Active inline double-click rename editor embedded inside a topbar tab pill.
#[derive(Debug, Clone, PartialEq)]
pub struct InlineTabRename {
    pub tab_id: TabId,
    pub field: TextFieldState,
}

/// Quick-pick presets for Ghostty-style `minimum_contrast` in Settings -> Appearance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MinimumContrastPreset {
    Default,
    Subtle,
    Readable,
}

impl MinimumContrastPreset {
    pub const ALL: [Self; 3] = [Self::Default, Self::Subtle, Self::Readable];

    pub const fn value(self) -> f32 {
        match self {
            Self::Default => 1.0,
            Self::Subtle => 1.1,
            Self::Readable => 3.0,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "1.0",
            Self::Subtle => "1.1",
            Self::Readable => "3.0",
        }
    }
}

/// Interactive actions emitted when clicking controls inside any open modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalAction {
    Close,
    SelectSettingsCategory(SettingsCategory),
    SetLanguage(LanguagePreference),
    OpenThemeBrowser,
    OpenFontBrowser,
    FontSizeDecrease,
    FontSizeReset,
    FontSizeIncrease,
    OpenUiFontBrowser,
    UiFontSizeDecrease,
    UiFontSizeReset,
    UiFontSizeIncrease,
    OpacityDecrease,
    OpacityIncrease,
    SetMinimumContrast(MinimumContrastPreset),
    FocusSettingsField(SettingsFieldId),
    TogglePasswordReveal,
    ToggleHistoryEnabled,
    ToggleHistoryEncryptScrollback,
    RequestClearHistoryCache,
    ConfirmClearHistoryCache,
    CancelClearHistoryCache,
    StartRecordKeybinding(KeyActionId),
    CancelRecordKeybinding,
    ResetKeybinding(KeyActionId),
    ResetAllKeybindings,
    ConfirmConflictReplace,
    CancelConflict,
    ToggleRemoteEnabled,
    ToggleRemoteLocalEcho,
    OpenRemoteLoginFromSettings,
    LogoutFromRemoteHost,
    CopyPublicUrl,
    CopyRemoteToken,
    CopyFixedUrl,
    RetryRemoteTunnel,
    RegenerateRemotePassword,
    CopyTunnelLog,
    FitRemotePty,
    OpenConfigFile,
    RequestStopServer,
    ConfirmStopServer,
    CancelStopServer,
    SetSearchTemplatePreset(String),
    SetUrlClickMode(UrlClickMode),
    SaveSettings,
    // Track 1: SSH Quick Connect
    SaveSshHost,
    CancelEditSshHost,
    EditSshHost(usize),
    DeleteSshHost(usize),
    // Track 2: Coding Agent Notifications & Task Detection
    SetAgentNotificationPolicy(NotificationPolicy),
    SetTaskNotificationPolicy(NotificationPolicy),
    ToggleIncludePromptSummary,
    ToggleTaskDetectionEnabled,
    ToggleTaskFamily(TaskFamily),
    // Track 4 + #23: Accidental Close Guard
    CloseTabConfirm(TabId),
    CloseTabCancel,
    CloseOtherTabsConfirm,
    CloseOtherTabsCancel,
    CommandPaletteFocusField,
    CommandPaletteExecute(KeyActionId),
    CommandPaletteClose,
    SetConfirmCloseTabMode(ConfirmCloseTabMode),
    // Track 6: Power, Cursor & Smooth Scroll
    SetCursorStyle(CursorStyleConfig),
    SetCursorBlink(CursorBlinkMode),
    ToggleSmoothScroll,
    SetPowerSavingMode(PowerSavingMode),
    ThemeBrowserFocusSearch,
    ThemeBrowserSetFilter(ThemeFilter),
    ThemeBrowserShowMore,
    ThemeBrowserSelectPreview(String),
    ThemeBrowserConfirm,
    ThemeBrowserCancel,
    FontBrowserFocusSearch,
    FontBrowserSelectPreview(String),
    FontBrowserConfirm,
    FontBrowserCancel,
    WorkspaceRenameFocusField,
    WorkspaceRenameConfirm,
    WorkspaceRenameCancel,
    WorkspaceIconPickerSelect(WorkspaceId, String),
    WorkspaceIconPickerCancel,
    DeleteWorkspaceConfirm(WorkspaceId),
    DeleteWorkspaceCancel,
    QuitKeepServerConfirm,
    QuitAndStopServerConfirm,
    QuitCancel,
    QuitStopServerConfirm,
    QuitStopServerCancel,
    DismissNotice,
    SwitchToLocal,
    QuitFromRemoteModal,
    RetryRemoteConnect,
    EditRemoteLoginUrl,
    OpenRemoteLoginFromStopped,
    RemoteLoginFocusUrl,
    ToggleRemoteLoginReveal,
    ToggleRememberRemoteLogin,
    SubmitRemoteLogin,
    CancelRemoteLogin,
}

// ---------------------------------------------------------------------------
// Computed visual layouts consumed by `chrome::hit_test` & `render_scene`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ModalSectionCard {
    pub rect: RectF,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModalLabelVisual {
    pub x: f32,
    pub y: f32,
    pub max_w: f32,
    pub text: String,
    pub bold: bool,
    pub muted: bool,
    pub danger: bool,
    pub scale: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModalButtonVisual {
    pub rect: RectF,
    pub label: String,
    pub target: ModalAction,
    pub enabled: bool,
    pub active: bool,
    pub hovered: bool,
    pub danger: bool,
    pub ui_icon: Option<UiIconId>,
    /// When `Some(checked)`, rendered by `render_scene` as a self-drawn checkbox box
    /// (`14×14pt` rounded square + checkmark glyph when `true`) beside `label`.
    pub checkbox: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModalTextFieldVisual {
    pub rect: RectF,
    pub field: TextFieldState,
    pub focused: bool,
    pub target: ModalAction,
    pub reveal_button: Option<ModalButtonVisual>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModalSwatchCardVisual {
    pub rect: RectF,
    pub swatch: ThemeSwatchPreview,
    pub selected: bool,
    pub hovered: bool,
    pub target: ModalAction,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModalFontRowVisual {
    pub rect: RectF,
    pub font_name: String,
    pub selected: bool,
    pub hovered: bool,
    pub target: ModalAction,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModalIconTileVisual {
    pub rect: RectF,
    pub icon_index: u8,
    pub label: String,
    pub category: String,
    pub selected: bool,
    pub hovered: bool,
    pub target: ModalAction,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModalProgressBarVisual {
    pub rect: RectF,
    pub progress: f32,
    pub danger: bool,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModalLayout {
    pub backdrop_dismissible: bool,
    pub modal_rect: RectF,
    pub title: String,
    pub close_button: Option<ModalButtonVisual>,
    pub sidebar_rect: Option<RectF>,
    pub static_cards: Vec<ModalSectionCard>,
    pub static_progress_bars: Vec<ModalProgressBarVisual>,
    pub static_labels: Vec<ModalLabelVisual>,
    pub static_buttons: Vec<ModalButtonVisual>,
    pub static_fields: Vec<ModalTextFieldVisual>,
    pub scroll_viewport: Option<RectF>,
    pub scroll_content_h: f32,
    pub scroll_y: f32,
    pub scroll_cards: Vec<ModalSectionCard>,
    pub scroll_labels: Vec<ModalLabelVisual>,
    pub scroll_buttons: Vec<ModalButtonVisual>,
    pub scroll_fields: Vec<ModalTextFieldVisual>,
    pub scroll_progress_bars: Vec<ModalProgressBarVisual>,
    pub scroll_swatches: Vec<ModalSwatchCardVisual>,
    pub scroll_font_rows: Vec<ModalFontRowVisual>,
    pub scroll_icon_tiles: Vec<ModalIconTileVisual>,
    pub font_preview_rect: Option<RectF>,
    pub font_preview_name: Option<String>,
    pub font_preview_size: f32,
    pub font_preview_use_ui_font: bool,
}

impl ModalLayout {
    pub fn max_scroll(&self) -> f32 {
        match self.scroll_viewport {
            Some(vp) => (self.scroll_content_h - vp.h).max(0.0),
            None => 0.0,
        }
    }

    pub fn hit_test(&self, x: f32, y: f32) -> HitTarget {
        if let Some(close) = &self.close_button
            && close.rect.contains(x, y)
            && close.enabled
        {
            return HitTarget::ModalItem(close.target.clone());
        }

        // Scrollable viewport controls (strictly clipped to scroll_viewport!)
        if let Some(vp) = self.scroll_viewport
            && vp.contains(x, y)
        {
            for tf in &self.scroll_fields {
                if let Some(rev) = &tf.reveal_button
                    && rev.rect.contains(x, y)
                    && rev.enabled
                {
                    return HitTarget::ModalItem(rev.target.clone());
                }
                if tf.rect.contains(x, y) {
                    return HitTarget::ModalItem(tf.target.clone());
                }
            }
            for btn in &self.scroll_buttons {
                if btn.rect.contains(x, y) {
                    if btn.enabled {
                        return HitTarget::ModalItem(btn.target.clone());
                    }
                    return HitTarget::ModalSurface;
                }
            }
            for sw in &self.scroll_swatches {
                if sw.rect.contains(x, y) {
                    return HitTarget::ModalItem(sw.target.clone());
                }
            }
            for fr in &self.scroll_font_rows {
                if fr.rect.contains(x, y) {
                    return HitTarget::ModalItem(fr.target.clone());
                }
            }
            for tile in &self.scroll_icon_tiles {
                if tile.rect.contains(x, y) {
                    return HitTarget::ModalItem(tile.target.clone());
                }
            }
        }

        // Static header/sidebar/toolbar/footer controls
        for tf in &self.static_fields {
            if let Some(rev) = &tf.reveal_button
                && rev.rect.contains(x, y)
                && rev.enabled
            {
                return HitTarget::ModalItem(rev.target.clone());
            }
            if tf.rect.contains(x, y) {
                return HitTarget::ModalItem(tf.target.clone());
            }
        }
        for btn in &self.static_buttons {
            if btn.rect.contains(x, y) {
                if btn.enabled {
                    return HitTarget::ModalItem(btn.target.clone());
                }
                return HitTarget::ModalSurface;
            }
        }

        if self.modal_rect.contains(x, y) {
            HitTarget::ModalSurface
        } else {
            HitTarget::ModalBackdrop
        }
    }
}

/// Strictly clamps a modal card inside `(win_w, win_h)` with a 12pt margin per edge.
pub fn clamp_modal_rect(desired_w: f32, desired_h: f32, win_w: f32, win_h: f32) -> RectF {
    let safe_w = if win_w.is_finite() { win_w.max(0.0) } else { 0.0 };
    let safe_h = if win_h.is_finite() { win_h.max(0.0) } else { 0.0 };
    let w = desired_w.min((safe_w - 24.0).max(0.0));
    let h = desired_h.min((safe_h - 24.0).max(0.0));
    let x = ((safe_w - w) * 0.5).max(0.0);
    let y = ((safe_h - h) * 0.5).max(0.0);
    RectF::new(x, y, w, h)
}

/// Context required to lay out any active modal cleanly.
pub(crate) struct ModalLayoutInput<'a> {
    pub modal: &'a ActiveModal,
    pub win_w: f32,
    pub win_h: f32,
    pub is_macos: bool,
    pub is_remote: bool,
    pub remote_host_label: Option<&'a str>,
    pub remote_listening: Option<&'a str>,
    pub remote_tunnel: &'a RemoteTunnelState,
    pub remote_tunnel_logs: &'a [TunnelLogEntry],
    pub connected_clients: usize,
    pub history_dir_display: &'a str,
    pub history_encryption_paused: bool,
    pub config: &'a Config,
    pub resolved_theme_name: &'a str,
    pub status_message: Option<&'a str>,
    pub hovered_target: Option<&'a HitTarget>,
    pub ui_char_advance: f32,
    pub ui_line_height: f32,
    pub ui_font_metrics: Option<&'a UiFontMetrics>,
    pub power_tier: PowerTier,
}

impl ModalLayoutInput<'_> {
    fn ui_metrics(&self) -> UiMetrics {
        UiMetrics::from_font_size(self.config.ui_font_size)
    }

    fn effective_char_advance(&self) -> f32 {
        if self.ui_char_advance.is_finite() && self.ui_char_advance > 0.0 {
            self.ui_char_advance
        } else {
            self.ui_metrics().char_w
        }
    }

    fn effective_line_height(&self) -> f32 {
        if self.ui_line_height.is_finite() && self.ui_line_height > 0.0 {
            self.ui_line_height
        } else {
            self.ui_metrics().line_h
        }
    }

    fn effective_ui_font_metrics(&self) -> Cow<'_, UiFontMetrics> {
        if let Some(m) = self.ui_font_metrics {
            Cow::Borrowed(m)
        } else {
            Cow::Owned(UiFontMetrics::fallback(
                self.effective_char_advance(),
                self.ui_metrics().cell_h,
            ))
        }
    }
}

pub(crate) const MAX_VISIBLE_TUNNEL_LOG_LINES: usize = 12;

pub(crate) fn tunnel_stage_label(stage: TunnelStage, lang: Language) -> &'static str {
    match stage {
        TunnelStage::Provisioning => t(lang, StrKey::TunnelStageProvisioning),
        TunnelStage::DiscoveringEdge => t(lang, StrKey::TunnelStageDiscoveringEdge),
        TunnelStage::ConnectingQuic => t(lang, StrKey::TunnelStageConnectingQuic),
        TunnelStage::Registering => t(lang, StrKey::TunnelStageRegistering),
        TunnelStage::Backoff => t(lang, StrKey::TunnelStageRetrying),
    }
}

pub(crate) fn measure_button_width_scaled(
    label: &str,
    has_icon: bool,
    min_w: f32,
    max_w: f32,
    ui_font: &UiFontMetrics,
) -> f32 {
    let text_w = ui_font.measure_text(label, false, 0.86);
    let icon_extra = if has_icon { 22.0 } else { 0.0 };
    let lo = min_w.min(max_w).max(0.0);
    let hi = max_w.max(lo);
    (text_w + icon_extra + 18.0).clamp(lo, hi)
}

#[allow(dead_code)]
pub(crate) fn measure_button_width(label: &str, has_icon: bool, min_w: f32, max_w: f32) -> f32 {
    let fallback = UiFontMetrics::fallback(7.5, 15.5);
    measure_button_width_scaled(label, has_icon, min_w, max_w, &fallback)
}

pub(crate) fn measure_checkbox_width_scaled(label: &str, max_w: f32, ui_font: &UiFontMetrics) -> f32 {
    let text_w = ui_font.measure_text(label, false, 0.85);
    let box_extra = (ui_font.cell_w * 3.4).max(28.0);
    (text_w + box_extra).clamp(0.0, max_w.max(0.0))
}

fn is_feedback_danger(fb: &str, lang: Language) -> bool {
    let err_prefix = t(lang, StrKey::CommonErrorWithDetail)
        .split("{detail}")
        .next()
        .unwrap_or("Error:");
    let save_err_prefix = t(lang, StrKey::RuntimeConfigSaveFailed)
        .split("{detail}")
        .next()
        .unwrap_or("Config save failed:");
    fb.starts_with("Error")
        || fb.contains("failed")
        || fb.contains("Invalid")
        || (!err_prefix.is_empty() && fb.starts_with(err_prefix))
        || (!save_err_prefix.is_empty() && fb.starts_with(save_err_prefix))
        || fb == t(lang, StrKey::RuntimeRemotePasswordEmpty)
        || fb == t(lang, StrKey::SettingsSshValidationEmpty)
        || fb == t(lang, StrKey::SettingsSshValidationInvalidChars)
        || fb == t(lang, StrKey::SettingsSshValidationTooLong)
}

pub(crate) fn format_tunnel_log_entry(entry: &TunnelLogEntry) -> String {
    let day_secs = entry.timestamp_secs % 86_400;
    let hours = day_secs / 3_600;
    let minutes = (day_secs % 3_600) / 60;
    let seconds = day_secs % 60;
    let level = match entry.level {
        TunnelLogLevel::Info => "INFO",
        TunnelLogLevel::Warn => "WARN",
        TunnelLogLevel::Error => "ERR",
    };
    format!("{hours:02}:{minutes:02}:{seconds:02} [{level}] {}", entry.message)
}

pub(crate) fn compute_modal_layout(input: &ModalLayoutInput<'_>) -> Option<ModalLayout> {
    match input.modal {
        ActiveModal::None => None,
        ActiveModal::Settings {
            category,
            scroll_y,
            recording_action,
            pending_conflict,
            fields,
            confirm_clear_history,
            confirm_stop_server,
            save_feedback,
        } => Some(build_settings_modal(
            input,
            *category,
            *scroll_y,
            *recording_action,
            pending_conflict.as_ref(),
            fields,
            *confirm_clear_history,
            *confirm_stop_server,
            save_feedback.as_deref(),
        )),
        ActiveModal::ThemeBrowser {
            search,
            search_focused,
            filter,
            show_more,
            scroll_y,
            preview_theme,
            swatches,
            ..
        } => Some(build_theme_browser_modal(
            input,
            search,
            *search_focused,
            *filter,
            *show_more,
            *scroll_y,
            preview_theme,
            swatches,
        )),
        ActiveModal::FontBrowser {
            target,
            search,
            search_focused,
            scroll_y,
            available_fonts,
            preview_font,
            ..
        } => Some(build_font_browser_modal(
            input,
            *target,
            search,
            *search_focused,
            *scroll_y,
            available_fonts,
            preview_font,
        )),
        ActiveModal::WorkspaceRename { field, .. } => Some(build_workspace_rename_modal(input, field)),
        ActiveModal::WorkspaceIconPicker {
            workspace_id,
            workspace_name,
            current_icon,
            scroll_y,
        } => Some(build_workspace_icon_picker_modal(
            input,
            workspace_id,
            workspace_name,
            current_icon,
            *scroll_y,
        )),
        ActiveModal::ConfirmDeleteWorkspace {
            workspace_id,
            workspace_name,
        } => Some(build_confirm_delete_workspace_modal(
            input,
            workspace_id,
            workspace_name,
        )),
        ActiveModal::ConfirmCloseTab {
            tab_id,
            tab_title,
            guard,
        } => Some(build_confirm_close_tab_modal(
            input, tab_id, tab_title, guard,
        )),
        ActiveModal::ConfirmCloseOtherTabs { tab_ids } => {
            Some(build_confirm_close_other_tabs_modal(input, tab_ids.len()))
        }
        ActiveModal::CommandPalette {
            field,
            selected,
            scroll_y,
        } => Some(build_command_palette_modal(
            input,
            field,
            *selected,
            *scroll_y,
        )),
        ActiveModal::ConfirmQuit { remaining_secs, .. } => {
            Some(build_confirm_quit_modal(input, *remaining_secs))
        }
        ActiveModal::ConfirmQuitStopServer => Some(build_confirm_quit_stop_server_modal(input)),
        ActiveModal::Notice { title, message } => Some(build_notice_modal(input, title, message)),
        ActiveModal::RemoteConnecting {
            host_display,
            stage,
            progress_pct,
        } => Some(build_remote_connecting_modal(
            input,
            host_display,
            *stage,
            *progress_pct,
        )),
        ActiveModal::RemoteConnectFailed {
            host_display,
            summary,
            detail,
            retryable,
            can_edit_url,
            ..
        } => Some(build_remote_connect_failed_modal(
            input,
            host_display,
            summary,
            detail,
            *retryable,
            *can_edit_url,
        )),
        ActiveModal::RemoteServerStopped {
            host_display,
            reason,
        } => Some(build_remote_server_stopped_modal(
            input,
            host_display,
            *reason,
        )),
        ActiveModal::RemoteLogin {
            url_field,
            remember,
            error_message,
            ..
        } => Some(build_remote_login_modal(
            input,
            url_field,
            *remember,
            error_message.as_deref(),
        )),
    }
}

pub(crate) fn is_modal_hovered(hovered_target: Option<&HitTarget>, action: &ModalAction) -> bool {
    matches!(hovered_target, Some(HitTarget::ModalItem(a)) if a == action)
}

/// Wraps modal prose to fit inside `max_w` logical points using the same glyph advance
/// Wraps modal prose using the active UI font's measured logical advances (`UiFontMetrics`).
pub(crate) fn wrap_modal_text_with_advance(
    text: &str,
    max_w: f32,
    scale: f32,
    ui_font: &UiFontMetrics,
) -> Vec<String> {
    let advance = (ui_font.cell_w * scale).max(1.0);
    if max_w <= advance || text.is_empty() {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![text.to_string()]
        };
    }

    let char_w = |ch: char| -> f32 { ui_font.char_advance(ch, false, scale) };
    let str_w = |s: &str| -> f32 { s.chars().map(char_w).sum() };

    let mut lines = Vec::new();
    for raw_para in text.split('\n') {
        let para = raw_para.trim_end_matches('\r');
        if para.is_empty() {
            lines.push(String::new());
            continue;
        }

        let mut cur = String::new();
        let mut cur_w = 0.0_f32;
        let mut last_space_byte: Option<usize> = None;

        for ch in para.chars() {
            let is_ws = ch == ' ' || ch == '\t';
            if is_ws && cur.is_empty() {
                continue;
            }
            let w = char_w(ch);

            if cur_w + w <= max_w + 0.001 {
                if is_ws {
                    last_space_byte = Some(cur.len());
                }
                cur.push(ch);
                cur_w += w;
                continue;
            }

            if cur.is_empty() {
                // Pathologically narrow max_w smaller than one wide char: emit char to guarantee progress.
                cur.push(ch);
                lines.push(std::mem::take(&mut cur));
                cur_w = 0.0;
                last_space_byte = None;
                continue;
            }

            if is_ws {
                let flushed = cur.trim_end().to_string();
                if !flushed.is_empty() {
                    lines.push(flushed);
                }
                cur.clear();
                cur_w = 0.0;
                last_space_byte = None;
                continue;
            }

            if let Some(split_at) = last_space_byte {
                let head = cur[..split_at].trim_end().to_string();
                let tail = cur[split_at..].trim_start().to_string();
                if !head.is_empty() {
                    lines.push(head);
                }
                cur = tail;
                cur_w = str_w(&cur);
                last_space_byte = None;

                if cur_w + w <= max_w + 0.001 {
                    cur.push(ch);
                    cur_w += w;
                } else {
                    if !cur.is_empty() {
                        lines.push(std::mem::take(&mut cur));
                    }
                    cur.push(ch);
                    cur_w = w;
                }
            } else {
                // No whitespace break point on this line (e.g. CJK prose or long unbroken token).
                let flushed = cur.trim_end().to_string();
                if !flushed.is_empty() {
                    lines.push(flushed);
                }
                cur.clear();
                cur.push(ch);
                cur_w = w;
                last_space_byte = None;
            }
        }

        let tail = cur.trim_end().to_string();
        if !tail.is_empty() {
            lines.push(tail);
        }
    }

    lines
}
