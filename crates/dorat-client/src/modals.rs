//! Self-drawn modals, macOS-style scrollable Settings window, dedicated Theme & Font
//! browsers, inline tab rename, and selection right-click context menu.
//!
//! All modal dimensions strictly clamp to:
//! `w = desired_w.min((win_w - 24.0).max(0.0))`
//! `h = desired_h.min((win_h - 24.0).max(0.0))`
//! guaranteeing safe layout even at 6pt minimum `80×25` windows (`~296×221pt`).

use std::path::PathBuf;
use std::time::Instant;

use dorat_core::Rgb;
use dorat_core::config::{
    Config, ConfigPatch, MAX_FONT_SIZE, MAX_HISTORY_SCREEN_MAX_LINES,
    MAX_HISTORY_SHELL_MAX_ENTRIES, MAX_OPACITY, MAX_SCROLLBACK_MAX_BYTES, MIN_FONT_SIZE,
    MIN_OPACITY, UrlClickMode, is_valid_search_url_template,
};
use dorat_core::icons::{
    DEFAULT_WORKSPACE_ICON_ID, UiIconId, WORKSPACE_ICONS, resolve_workspace_icon,
};
use dorat_core::keybindings::{KeyActionId, KeyBinding};
use dorat_core::protocol::{RemoteTunnelState, TunnelLogEntry, TunnelLogLevel, TunnelStage};
use dorat_core::security::MIN_REMOTE_PASSWORD_LEN;
use dorat_core::theme::resolve_theme_spec;
use dorat_core::workspace::{TabId, WorkspaceId};

use crate::chrome::{HitTarget, RectF};
use crate::text_field::{TextFieldState, is_wide_ui_char};

/// Six macOS System Settings sidebar categories covering every `config.toml` option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SettingsCategory {
    #[default]
    Appearance,
    Terminal,
    History,
    Keybindings,
    Remote,
    Content,
}

impl SettingsCategory {
    pub const ALL: [SettingsCategory; 6] = [
        Self::Appearance,
        Self::Terminal,
        Self::History,
        Self::Keybindings,
        Self::Remote,
        Self::Content,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Terminal => "Terminal",
            Self::History => "History",
            Self::Keybindings => "Keybindings",
            Self::Remote => "Remote",
            Self::Content => "Content",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Appearance => "Theme",
            Self::Terminal => "Term",
            Self::History => "Hist",
            Self::Keybindings => "Keys",
            Self::Remote => "Net",
            Self::Content => "URL",
        }
    }

    pub const fn icon(self) -> UiIconId {
        match self {
            Self::Appearance => UiIconId::Theme,
            Self::Terminal => UiIconId::Font,
            Self::History => UiIconId::History,
            Self::Keybindings => UiIconId::Keyboard,
            Self::Remote => UiIconId::Globe,
            Self::Content => UiIconId::Spark,
        }
    }
}

/// Identifies each editable `TextFieldState` inside `ActiveModal::Settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsFieldId {
    Shell,
    ScrollbackMb,
    HistoryScreenMaxLines,
    HistoryShellMaxEntries,
    RemotePassword,
    RemotePort,
    ContentSearchUrlTemplate,
}

impl SettingsFieldId {
    pub fn fields_in_category(category: SettingsCategory, is_remote: bool) -> &'static [Self] {
        match category {
            SettingsCategory::Appearance | SettingsCategory::Keybindings => &[],
            SettingsCategory::Terminal => &[Self::Shell, Self::ScrollbackMb],
            SettingsCategory::History => {
                &[Self::HistoryScreenMaxLines, Self::HistoryShellMaxEntries]
            }
            SettingsCategory::Remote => {
                if is_remote {
                    &[]
                } else {
                    &[Self::RemotePort, Self::RemotePassword]
                }
            }
            SettingsCategory::Content => &[Self::ContentSearchUrlTemplate],
        }
    }
}

/// All text input buffers inside `ActiveModal::Settings`.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsFields {
    pub shell: TextFieldState,
    pub scrollback_mb: TextFieldState,
    pub scrollback_mb_initial: String,
    pub history_screen_max_lines: TextFieldState,
    pub history_shell_max_entries: TextFieldState,
    pub remote_password: TextFieldState,
    pub remote_port: TextFieldState,
    pub content_search_url_template: TextFieldState,
    pub focused: Option<SettingsFieldId>,
}

impl SettingsFields {
    pub fn from_config(cfg: &Config) -> Self {
        let mb = cfg.scrollback_max_bytes / (1024 * 1024);
        let scrollback_mb_initial = mb.to_string();
        Self {
            shell: TextFieldState::new(cfg.shell.as_deref().unwrap_or(""))
                .with_placeholder("Auto-detect system default shell"),
            scrollback_mb: TextFieldState::new(&scrollback_mb_initial).with_placeholder("8"),
            scrollback_mb_initial,
            history_screen_max_lines: TextFieldState::new(cfg.history.screen_max_lines.to_string())
                .with_placeholder("5000"),
            history_shell_max_entries: TextFieldState::new(
                cfg.history.shell_max_entries.to_string(),
            )
            .with_placeholder("2000"),
            remote_password: TextFieldState::new(&cfg.remote.password)
                .with_password(true)
                .with_placeholder("Minimum 12 characters"),
            remote_port: TextFieldState::new(cfg.remote.port.to_string()).with_placeholder("31577"),
            content_search_url_template: TextFieldState::new(&cfg.content.search_url_template)
                .with_placeholder("https://www.google.com/search?q={query}"),
            focused: None,
        }
    }

    pub fn get(&self, id: SettingsFieldId) -> &TextFieldState {
        match id {
            SettingsFieldId::Shell => &self.shell,
            SettingsFieldId::ScrollbackMb => &self.scrollback_mb,
            SettingsFieldId::HistoryScreenMaxLines => &self.history_screen_max_lines,
            SettingsFieldId::HistoryShellMaxEntries => &self.history_shell_max_entries,
            SettingsFieldId::RemotePassword => &self.remote_password,
            SettingsFieldId::RemotePort => &self.remote_port,
            SettingsFieldId::ContentSearchUrlTemplate => &self.content_search_url_template,
        }
    }

    pub fn get_mut(&mut self, id: SettingsFieldId) -> &mut TextFieldState {
        match id {
            SettingsFieldId::Shell => &mut self.shell,
            SettingsFieldId::ScrollbackMb => &mut self.scrollback_mb,
            SettingsFieldId::HistoryScreenMaxLines => &mut self.history_screen_max_lines,
            SettingsFieldId::HistoryShellMaxEntries => &mut self.history_shell_max_entries,
            SettingsFieldId::RemotePassword => &mut self.remote_password,
            SettingsFieldId::RemotePort => &mut self.remote_port,
            SettingsFieldId::ContentSearchUrlTemplate => &mut self.content_search_url_template,
        }
    }

    pub fn focused_field(&self) -> Option<&TextFieldState> {
        self.focused.map(|id| self.get(id))
    }

    pub fn focused_field_mut(&mut self) -> Option<&mut TextFieldState> {
        self.focused.map(|id| self.get_mut(id))
    }

    pub fn cycle_focus(&mut self, category: SettingsCategory, is_remote: bool) {
        let list = SettingsFieldId::fields_in_category(category, is_remote);
        if list.is_empty() {
            self.focused = None;
            return;
        }
        let next = match self.focused.and_then(|cur| list.iter().position(|f| *f == cur)) {
            Some(idx) => list[(idx + 1) % list.len()],
            None => list[0],
        };
        self.focused = Some(next);
    }

    /// Validates all fields in `category` (or all fields when saving) and produces atomic `ConfigPatch`es.
    /// Returns `Err(summary)` and sets inline `.error` on invalid fields if validation fails.
    pub fn validate_and_collect_patches(
        &mut self,
        current: &Config,
        is_remote: bool,
    ) -> Result<Vec<ConfigPatch>, String> {
        let mut patches = Vec::new();
        let mut first_error: Option<String> = None;
        let mut record_err = |field: &mut TextFieldState, msg: String| {
            if first_error.is_none() {
                first_error = Some(msg.clone());
            }
            field.set_error(Some(msg));
        };

        // 1. Shell
        self.shell.set_error(None);
        let shell_trimmed = self.shell.text.trim();
        let shell_opt = if shell_trimmed.is_empty() {
            None
        } else {
            Some(shell_trimmed.to_string())
        };
        if shell_opt != current.shell {
            patches.push(ConfigPatch::Shell(shell_opt));
        }

        // 2. Scrollback MB (only parse & patch when edited, preserving non-integer-MiB values)
        self.scrollback_mb.set_error(None);
        if self.scrollback_mb.text != self.scrollback_mb_initial {
            match self.scrollback_mb.text.trim().parse::<usize>() {
                Ok(mb) if mb.saturating_mul(1024 * 1024) <= MAX_SCROLLBACK_MAX_BYTES => {
                    let bytes = mb.saturating_mul(1024 * 1024);
                    if bytes != current.scrollback_max_bytes {
                        patches.push(ConfigPatch::ScrollbackMaxBytes(bytes));
                    }
                }
                _ => record_err(
                    &mut self.scrollback_mb,
                    format!("Enter 0..={} MB", MAX_SCROLLBACK_MAX_BYTES / (1024 * 1024)),
                ),
            }
        }

        // 3. History screen max lines
        self.history_screen_max_lines.set_error(None);
        match self.history_screen_max_lines.text.trim().parse::<usize>() {
            Ok(lines) if lines <= MAX_HISTORY_SCREEN_MAX_LINES => {
                if lines != current.history.screen_max_lines {
                    patches.push(ConfigPatch::HistoryScreenMaxLines(lines));
                }
            }
            _ => record_err(
                &mut self.history_screen_max_lines,
                format!("Enter 0..={MAX_HISTORY_SCREEN_MAX_LINES}"),
            ),
        }

        // 4. History shell max entries
        self.history_shell_max_entries.set_error(None);
        match self.history_shell_max_entries.text.trim().parse::<usize>() {
            Ok(entries) if entries <= MAX_HISTORY_SHELL_MAX_ENTRIES => {
                if entries != current.history.shell_max_entries {
                    patches.push(ConfigPatch::HistoryShellMaxEntries(entries));
                }
            }
            _ => record_err(
                &mut self.history_shell_max_entries,
                format!("Enter 0..={MAX_HISTORY_SHELL_MAX_ENTRIES}"),
            ),
        }

        // 5. Remote settings (local client only: 127.0.0.1 port + password)
        if !is_remote {
            self.remote_password.set_error(None);
            let pw = &self.remote_password.text;
            if !pw.is_empty() && pw.chars().count() < MIN_REMOTE_PASSWORD_LEN {
                record_err(
                    &mut self.remote_password,
                    format!("Password must be empty or >= {MIN_REMOTE_PASSWORD_LEN} chars"),
                );
            } else if *pw != current.remote.password {
                patches.push(ConfigPatch::RemotePassword(pw.clone()));
            }

            self.remote_port.set_error(None);
            match self.remote_port.text.trim().parse::<u16>() {
                Ok(p) if p >= 1 => {
                    if p != current.remote.port {
                        patches.push(ConfigPatch::RemotePort(p));
                    }
                }
                _ => record_err(&mut self.remote_port, "Port must be 1..=65535".to_string()),
            }
        }

        // 6. Content search URL template
        self.content_search_url_template.set_error(None);
        let tpl = self.content_search_url_template.text.trim();
        if is_valid_search_url_template(tpl) {
            if tpl != current.content.search_url_template {
                patches.push(ConfigPatch::SearchUrlTemplate(tpl.to_string()));
            }
        } else {
            record_err(
                &mut self.content_search_url_template,
                "Must be http(s):// URL containing {query}".to_string(),
            );
        }

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(patches)
        }
    }
}

/// Filter tabs inside `ThemeBrowser`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeFilter {
    #[default]
    All,
    Dark,
    Light,
}

/// Target mode for writing a selected theme into `config.theme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeTargetMode {
    #[default]
    Single,
    LightOnly,
    DarkOnly,
}

/// Cached color swatch metadata for a discoverable theme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeSwatchPreview {
    pub name: String,
    pub is_dark: bool,
    pub bg: Rgb,
    pub fg: Rgb,
    pub cursor: Rgb,
    pub ansi_8: [Rgb; 8],
}

/// Builds preview swatches for all discoverable themes.
pub fn build_theme_swatches(
    available_themes: &[String],
    extra_dirs: &[PathBuf],
) -> Vec<ThemeSwatchPreview> {
    available_themes
        .iter()
        .map(|name| {
            let theme = resolve_theme_spec(name, true, extra_dirs);
            let mut ansi_8 = [Rgb::new(0, 0, 0); 8];
            ansi_8.copy_from_slice(&theme.palette[..8]);
            ThemeSwatchPreview {
                name: name.clone(),
                is_dark: theme.is_dark(),
                bg: theme.background,
                fg: theme.foreground,
                cursor: theme.cursor_color.unwrap_or(theme.foreground),
                ansi_8,
            }
        })
        .collect()
}

/// Composes a new `config.theme` specification from `original_spec`, `chosen_theme`,
/// and `target_mode` (preserving the other branch for `LightOnly` / `DarkOnly`).
pub fn compose_theme_spec(
    original_spec: &str,
    chosen_theme: &str,
    target_mode: ThemeTargetMode,
) -> String {
    let chosen = chosen_theme.trim();
    match target_mode {
        ThemeTargetMode::Single => chosen.to_string(),
        ThemeTargetMode::LightOnly => {
            let (_, existing_dark) = split_light_dark_spec(original_spec);
            let dark_name = existing_dark.unwrap_or("Catppuccin Mocha");
            format!("light:{chosen},dark:{dark_name}")
        }
        ThemeTargetMode::DarkOnly => {
            let (existing_light, _) = split_light_dark_spec(original_spec);
            let light_name = existing_light.unwrap_or("Catppuccin Latte");
            format!("light:{light_name},dark:{chosen}")
        }
    }
}

fn split_light_dark_spec(spec: &str) -> (Option<&str>, Option<&str>) {
    let trimmed = spec.trim();
    let mut light = None;
    let mut dark = None;
    let mut has_prefix = false;
    for part in trimmed.split(',') {
        let p = part.trim();
        if p.len() >= 6 && p[..6].eq_ignore_ascii_case("light:") {
            light = Some(p[6..].trim());
            has_prefix = true;
        } else if p.len() >= 5 && p[..5].eq_ignore_ascii_case("dark:") {
            dark = Some(p[5..].trim());
            has_prefix = true;
        }
    }
    if has_prefix {
        (light, dark)
    } else if !trimmed.is_empty() {
        (Some(trimmed), Some(trimmed))
    } else {
        (None, None)
    }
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
        target_mode: ThemeTargetMode,
        scroll_y: f32,
        original_theme: String,
        preview_theme: String,
        swatches: Vec<ThemeSwatchPreview>,
    },
    FontBrowser {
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
    ConfirmQuit {
        deadline: Instant,
        remaining_secs: u8,
    },
    ConfirmQuitStopServer,
    Notice {
        title: String,
        message: String,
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

/// Actions offered by the right-click selection context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuAction {
    Copy,
    Search,
}

/// State of the self-drawn right-click selection context menu.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuState {
    pub x: f32,
    pub y: f32,
    pub selected_text: String,
    pub hovered_idx: Option<usize>,
}

/// Interactive actions emitted when clicking controls inside any open modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalAction {
    Close,
    SelectSettingsCategory(SettingsCategory),
    OpenThemeBrowser,
    OpenFontBrowser,
    FontSizeDecrease,
    FontSizeReset,
    FontSizeIncrease,
    OpacityDecrease,
    OpacityIncrease,
    FocusSettingsField(SettingsFieldId),
    TogglePasswordReveal,
    ToggleHistoryEnabled,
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
    CopyPublicUrl,
    CopyRemoteToken,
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
    ThemeBrowserFocusSearch,
    ThemeBrowserSetFilter(ThemeFilter),
    ThemeBrowserSetTargetMode(ThemeTargetMode),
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

#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuItemLayout {
    pub rect: RectF,
    pub label: String,
    pub ui_icon: UiIconId,
    pub action: ContextMenuAction,
    pub hovered: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuLayout {
    pub rect: RectF,
    pub items: Vec<ContextMenuItemLayout>,
}

impl ContextMenuLayout {
    pub fn hit_test(&self, x: f32, y: f32) -> HitTarget {
        for item in &self.items {
            if item.rect.contains(x, y) {
                return HitTarget::ContextMenuItem(item.action);
            }
        }
        if self.rect.contains(x, y) {
            HitTarget::ModalSurface
        } else {
            HitTarget::ContextMenuBackdrop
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
pub struct ModalLayoutInput<'a> {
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
    pub config: &'a Config,
    pub resolved_theme_name: &'a str,
    pub status_message: Option<&'a str>,
    pub hovered_target: Option<&'a HitTarget>,
}

const MAX_VISIBLE_TUNNEL_LOG_LINES: usize = 12;

pub(crate) fn tunnel_stage_label(stage: TunnelStage) -> &'static str {
    match stage {
        TunnelStage::Provisioning => "Provisioning",
        TunnelStage::DiscoveringEdge => "Discovering Edge",
        TunnelStage::ConnectingQuic => "Connecting QUIC",
        TunnelStage::Registering => "Registering",
        TunnelStage::Backoff => "Retrying",
    }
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

pub fn compute_modal_layout(input: &ModalLayoutInput<'_>) -> Option<ModalLayout> {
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
            target_mode,
            scroll_y,
            preview_theme,
            swatches,
            ..
        } => Some(build_theme_browser_modal(
            input,
            search,
            *search_focused,
            *filter,
            *target_mode,
            *scroll_y,
            preview_theme,
            swatches,
        )),
        ActiveModal::FontBrowser {
            search,
            search_focused,
            scroll_y,
            available_fonts,
            preview_font,
            ..
        } => Some(build_font_browser_modal(
            input,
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
        ActiveModal::ConfirmQuit { remaining_secs, .. } => {
            Some(build_confirm_quit_modal(input, *remaining_secs))
        }
        ActiveModal::ConfirmQuitStopServer => Some(build_confirm_quit_stop_server_modal(input)),
        ActiveModal::Notice { title, message } => Some(build_notice_modal(input, title, message)),
    }
}

pub fn compute_context_menu_layout(
    menu: &ContextMenuState,
    win_w: f32,
    win_h: f32,
    hovered_target: Option<&HitTarget>,
) -> ContextMenuLayout {
    let w = 176.0_f32.min((win_w - 16.0).max(120.0));
    let item_h = 28.0_f32;
    let pad = 6.0_f32;
    let gap = 4.0_f32;
    let h = pad * 2.0 + item_h * 2.0 + gap;

    let x = if menu.x + w + 8.0 > win_w {
        (menu.x - w).max(8.0).min((win_w - w - 8.0).max(0.0))
    } else {
        menu.x.max(8.0)
    };
    let y = if menu.y + h + 8.0 > win_h {
        (menu.y - h).max(8.0).min((win_h - h - 8.0).max(0.0))
    } else {
        menu.y.max(8.0)
    };

    let inner_w = (w - pad * 2.0).max(0.0);
    let copy_rect = RectF::new(x + pad, y + pad, inner_w, item_h);
    let search_rect = RectF::new(x + pad, y + pad + item_h + gap, inner_w, item_h);

    let items = vec![
        ContextMenuItemLayout {
            rect: copy_rect,
            label: "Copy".to_string(),
            ui_icon: UiIconId::Copy,
            action: ContextMenuAction::Copy,
            hovered: menu.hovered_idx == Some(0)
                || hovered_target == Some(&HitTarget::ContextMenuItem(ContextMenuAction::Copy)),
        },
        ContextMenuItemLayout {
            rect: search_rect,
            label: "Search".to_string(),
            ui_icon: UiIconId::Search,
            action: ContextMenuAction::Search,
            hovered: menu.hovered_idx == Some(1)
                || hovered_target == Some(&HitTarget::ContextMenuItem(ContextMenuAction::Search)),
        },
    ];

    ContextMenuLayout {
        rect: RectF::new(x, y, w, h),
        items,
    }
}

fn is_modal_hovered(hovered_target: Option<&HitTarget>, action: &ModalAction) -> bool {
    matches!(hovered_target, Some(HitTarget::ModalItem(a)) if a == action)
}

#[allow(clippy::too_many_arguments)]
fn build_settings_modal(
    input: &ModalLayoutInput<'_>,
    category: SettingsCategory,
    raw_scroll_y: f32,
    recording_action: Option<KeyActionId>,
    pending_conflict: Option<&(KeyActionId, KeyActionId, KeyBinding)>,
    fields: &SettingsFields,
    confirm_clear_history: bool,
    confirm_stop_server: bool,
    save_feedback: Option<&str>,
) -> ModalLayout {
    let modal_rect = clamp_modal_rect(680.0, 480.0, input.win_w, input.win_h);
    let header_h = 34.0_f32.min(modal_rect.h);
    let footer_h = 38.0_f32.min((modal_rect.h - header_h).max(0.0));
    let collapsed = modal_rect.w < 560.0;

    let close_sz = 22.0_f32;
    let close_button = (modal_rect.w >= 40.0 && header_h >= 24.0).then(|| ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - close_sz - 8.0,
            modal_rect.y + (header_h - close_sz) * 0.5,
            close_sz,
            close_sz,
        ),
        label: String::new(),
        target: ModalAction::Close,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::Close),
        danger: false,
        ui_icon: Some(UiIconId::Close),
    });

    let mut static_buttons = Vec::new();
    let mut static_labels = Vec::new();
    let mut sidebar_rect = None;

    let (vp_x, vp_y, vp_w, vp_h) = if collapsed {
        let tabs_h = 28.0_f32.min((modal_rect.h - header_h - footer_h).max(0.0));
        let tab_count = SettingsCategory::ALL.len() as f32;
        let tab_gap = 3.0_f32;
        let avail_w = (modal_rect.w - 16.0).max(0.0);
        let tab_w = ((avail_w - tab_gap * (tab_count - 1.0)) / tab_count).max(0.0);
        for (idx, cat) in SettingsCategory::ALL.iter().enumerate() {
            let tx = modal_rect.x + 8.0 + (idx as f32) * (tab_w + tab_gap);
            let target = ModalAction::SelectSettingsCategory(*cat);
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(tx, modal_rect.y + header_h + 2.0, tab_w, (tabs_h - 4.0).max(0.0)),
                label: if tab_w >= 64.0 {
                    cat.short_label().to_string()
                } else {
                    String::new()
                },
                target: target.clone(),
                enabled: true,
                active: *cat == category,
                hovered: is_modal_hovered(input.hovered_target, &target),
                danger: false,
                ui_icon: Some(cat.icon()),
            });
        }
        (
            modal_rect.x + 8.0,
            modal_rect.y + header_h + tabs_h + 4.0,
            (modal_rect.w - 16.0).max(0.0),
            (modal_rect.h - header_h - tabs_h - footer_h - 8.0).max(0.0),
        )
    } else {
        let sb_w = 160.0_f32.min(modal_rect.w * 0.3);
        let sb_h = (modal_rect.h - header_h - footer_h).max(0.0);
        sidebar_rect = Some(RectF::new(modal_rect.x, modal_rect.y + header_h, sb_w, sb_h));
        let mut sy = modal_rect.y + header_h + 10.0;
        let row_h = 28.0_f32;
        for cat in SettingsCategory::ALL {
            let target = ModalAction::SelectSettingsCategory(cat);
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(modal_rect.x + 8.0, sy, (sb_w - 16.0).max(0.0), row_h),
                label: cat.label().to_string(),
                target: target.clone(),
                enabled: true,
                active: cat == category,
                hovered: is_modal_hovered(input.hovered_target, &target),
                danger: false,
                ui_icon: Some(cat.icon()),
            });
            sy += row_h + 4.0;
        }
        (
            modal_rect.x + sb_w + 10.0,
            modal_rect.y + header_h + 8.0,
            (modal_rect.w - sb_w - 20.0).max(0.0),
            (modal_rect.h - header_h - footer_h - 16.0).max(0.0),
        )
    };

    let scroll_viewport = RectF::new(vp_x, vp_y, vp_w, vp_h);
    let content_w = (vp_w - 10.0).max(0.0); // Reserve space for thin scrollbar

    // Build unshifted scrollable content first to measure exact content_h, then clamp scroll_y!
    let mut scroll_cards = Vec::new();
    let mut scroll_labels = Vec::new();
    let mut scroll_buttons = Vec::new();
    let mut scroll_fields = Vec::new();
    let mut scroll_progress_bars = Vec::new();

    let mut cy = 0.0_f32;
    let pad = 10.0_f32;
    let inner_w = (content_w - pad * 2.0).max(0.0);
    let row_h = 26.0_f32;
    let gap = 6.0_f32;

    match category {
        SettingsCategory::Appearance => {
            // Card 1: Theme
            let card_y = cy;
            cy += 24.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: format!("Active: {} ({})", input.resolved_theme_name, input.config.theme),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.85,
            });
            cy += 20.0;
            let theme_btn = ModalAction::OpenThemeBrowser;
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w.min(180.0), row_h),
                label: "Browse Themes...".to_string(),
                target: theme_btn.clone(),
                enabled: true,
                active: true,
                hovered: is_modal_hovered(input.hovered_target, &theme_btn),
                danger: false,
                ui_icon: Some(UiIconId::Theme),
            });
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some("Theme".to_string()),
            });
            cy += 10.0;

            // Card 2: Font & Opacity
            let card2_y = cy;
            cy += 24.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: format!("Font: {} ({:.0}pt)", input.config.font_family, input.config.font_size),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.85,
            });
            cy += 20.0;
            let font_btn = ModalAction::OpenFontBrowser;
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w.min(180.0), row_h),
                label: "Browse Fonts...".to_string(),
                target: font_btn.clone(),
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &font_btn),
                danger: false,
                ui_icon: Some(UiIconId::Font),
            });
            cy += row_h + gap;

            // Font size stepper
            let step_w = 34.0_f32.min(inner_w * 0.25);
            let mid_w = (inner_w - step_w * 2.0 - gap * 2.0).max(40.0);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, step_w, row_h),
                label: "A-".to_string(),
                target: ModalAction::FontSizeDecrease,
                enabled: input.config.font_size > MIN_FONT_SIZE,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontSizeDecrease),
                danger: false,
                ui_icon: None,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + gap, cy, mid_w, row_h),
                label: format!("Size: {:.0}pt (Reset)", input.config.font_size),
                target: ModalAction::FontSizeReset,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontSizeReset),
                danger: false,
                ui_icon: None,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + mid_w + gap * 2.0, cy, step_w, row_h),
                label: "A+".to_string(),
                target: ModalAction::FontSizeIncrease,
                enabled: input.config.font_size < MAX_FONT_SIZE,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontSizeIncrease),
                danger: false,
                ui_icon: None,
            });
            cy += row_h + gap;

            // Opacity stepper
            let opacity_pct = (input.config.opacity * 100.0).round() as u32;
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, step_w, row_h),
                label: "-".to_string(),
                target: ModalAction::OpacityDecrease,
                enabled: input.config.opacity > MIN_OPACITY + 0.001,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::OpacityDecrease),
                danger: false,
                ui_icon: None,
            });
            scroll_labels.push(ModalLabelVisual {
                x: pad + step_w + gap + 6.0,
                y: cy + 5.0,
                max_w: (mid_w - 12.0).max(0.0),
                text: format!("Opacity: {opacity_pct}%"),
                bold: false,
                muted: false,
                danger: false,
                scale: 0.9,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + mid_w + gap * 2.0, cy, step_w, row_h),
                label: "+".to_string(),
                target: ModalAction::OpacityIncrease,
                enabled: input.config.opacity < MAX_OPACITY - 0.001,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::OpacityIncrease),
                danger: false,
                ui_icon: None,
            });
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card2_y, content_w, cy - card2_y),
                title: Some("Font & Window".to_string()),
            });
        }
        SettingsCategory::Terminal => {
            let card_y = cy;
            cy += 24.0;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                "Default Shell (empty = system default)",
                SettingsFieldId::Shell,
                fields,
                input.hovered_target,
                false,
            );
            cy += 6.0;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                "Scrollback Memory Budget (MB)",
                SettingsFieldId::ScrollbackMb,
                fields,
                input.hovered_target,
                false,
            );
            cy += pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some("Shell & Buffer".to_string()),
            });
            cy += 10.0;

            let sys_card_y = cy;
            cy += 24.0;
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w, row_h),
                label: "Open config.toml".to_string(),
                target: ModalAction::OpenConfigFile,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::OpenConfigFile),
                danger: false,
                ui_icon: Some(UiIconId::ExternalLink),
            });
            cy += row_h + gap;
            if !input.is_remote {
                if confirm_stop_server {
                    let half_w = ((inner_w - gap) * 0.5).max(0.0);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, half_w, row_h),
                        label: "Confirm Stop All".to_string(),
                        target: ModalAction::ConfirmStopServer,
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::ConfirmStopServer,
                        ),
                        danger: true,
                        ui_icon: None,
                    });
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad + half_w + gap, cy, half_w, row_h),
                        label: "Cancel".to_string(),
                        target: ModalAction::CancelStopServer,
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::CancelStopServer,
                        ),
                        danger: false,
                        ui_icon: None,
                    });
                } else {
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, inner_w, row_h),
                        label: "Stop Background Server & Quit".to_string(),
                        target: ModalAction::RequestStopServer,
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::RequestStopServer,
                        ),
                        danger: true,
                        ui_icon: None,
                    });
                }
                cy += row_h + pad;
            } else {
                cy += pad - gap;
            }
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, sys_card_y, content_w, cy - sys_card_y),
                title: Some("Server & Config".to_string()),
            });
        }
        SettingsCategory::History => {
            let card_y = cy;
            cy += 24.0;
            let toggle = ModalAction::ToggleHistoryEnabled;
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w, row_h),
                label: if input.config.history.enabled {
                    "Screen & Shell History Persistence: On".to_string()
                } else {
                    "Screen & Shell History Persistence: Off".to_string()
                },
                target: toggle.clone(),
                enabled: true,
                active: input.config.history.enabled,
                hovered: is_modal_hovered(input.hovered_target, &toggle),
                danger: false,
                ui_icon: Some(UiIconId::History),
            });
            cy += row_h + gap;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                "Screen History Max Lines (0..=100000)",
                SettingsFieldId::HistoryScreenMaxLines,
                fields,
                input.hovered_target,
                false,
            );
            cy += 4.0;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                "Per-Tab Shell History Max Entries (0..=50000)",
                SettingsFieldId::HistoryShellMaxEntries,
                fields,
                input.hovered_target,
                false,
            );
            cy += 6.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: format!("Directory: {}", input.history_dir_display),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.82,
            });
            cy += 20.0;

            if confirm_clear_history {
                let half_w = ((inner_w - gap) * 0.5).max(0.0);
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: "Clear all screen & shell history files? (Keeps layouts)".to_string(),
                    bold: false,
                    muted: false,
                    danger: true,
                    scale: 0.84,
                });
                cy += 18.0;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, half_w, row_h),
                    label: "Confirm Clear".to_string(),
                    target: ModalAction::ConfirmClearHistoryCache,
                    enabled: !input.is_remote,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::ConfirmClearHistoryCache,
                    ),
                    danger: true,
                    ui_icon: Some(UiIconId::Trash),
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + half_w + gap, cy, half_w, row_h),
                    label: "Cancel".to_string(),
                    target: ModalAction::CancelClearHistoryCache,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::CancelClearHistoryCache,
                    ),
                    danger: false,
                    ui_icon: None,
                });
            } else {
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, inner_w.min(220.0), row_h),
                    label: "Clear History Cache".to_string(),
                    target: ModalAction::RequestClearHistoryCache,
                    enabled: !input.is_remote,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::RequestClearHistoryCache,
                    ),
                    danger: true,
                    ui_icon: Some(UiIconId::Trash),
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some("Persistence & Cache".to_string()),
            });
        }
        SettingsCategory::Keybindings => {
            if let Some((target_act, conflict_act, binding)) = pending_conflict {
                let warn_y = cy;
                cy += 8.0;
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: format!(
                        "{} is already used by {}",
                        binding.format_display(input.is_macos),
                        conflict_act.label()
                    ),
                    bold: true,
                    muted: false,
                    danger: true,
                    scale: 0.85,
                });
                cy += 18.0;
                let half_w = ((inner_w - gap) * 0.5).max(0.0);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, half_w, row_h),
                    label: format!("Replace for {}", target_act.label()),
                    target: ModalAction::ConfirmConflictReplace,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::ConfirmConflictReplace,
                    ),
                    danger: true,
                    ui_icon: None,
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + half_w + gap, cy, half_w, row_h),
                    label: "Cancel".to_string(),
                    target: ModalAction::CancelConflict,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CancelConflict),
                    danger: false,
                    ui_icon: None,
                });
                cy += row_h + 8.0;
                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, warn_y, content_w, cy - warn_y),
                    title: None,
                });
                cy += 8.0;
            }

            let card_y = cy;
            cy += 24.0;
            let reset_btn_w = 50.0_f32.min(inner_w * 0.22);
            let bind_btn_w = 112.0_f32.min(inner_w * 0.42);
            let label_w = (inner_w - bind_btn_w - reset_btn_w - gap * 2.0).max(40.0);

            for action in KeyActionId::ALL {
                let is_rec = recording_action == Some(action);
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy + 5.0,
                    max_w: label_w,
                    text: action.label().to_string(),
                    bold: is_rec,
                    muted: false,
                    danger: false,
                    scale: 0.85,
                });
                let bind_label = if is_rec {
                    "Press keys... (Esc)".to_string()
                } else {
                    input
                        .config
                        .keybindings
                        .get(action)
                        .map(|b| b.format_display(input.is_macos))
                        .unwrap_or_else(|| "Unbound".to_string())
                };
                let rec_target = if is_rec {
                    ModalAction::CancelRecordKeybinding
                } else {
                    ModalAction::StartRecordKeybinding(action)
                };
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + label_w + gap, cy, bind_btn_w, row_h),
                    label: bind_label,
                    target: rec_target.clone(),
                    enabled: true,
                    active: is_rec,
                    hovered: is_modal_hovered(input.hovered_target, &rec_target),
                    danger: false,
                    ui_icon: None,
                });
                let rst_target = ModalAction::ResetKeybinding(action);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + label_w + bind_btn_w + gap * 2.0, cy, reset_btn_w, row_h),
                    label: "Reset".to_string(),
                    target: rst_target.clone(),
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &rst_target),
                    danger: false,
                    ui_icon: None,
                });
                cy += row_h + 4.0;
            }
            cy += 4.0;
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w.min(200.0), row_h),
                label: "Reset All Keybindings".to_string(),
                target: ModalAction::ResetAllKeybindings,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::ResetAllKeybindings),
                danger: true,
                ui_icon: Some(UiIconId::Keyboard),
            });
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some("Shortcuts (24 Actions)".to_string()),
            });
        }
        SettingsCategory::Remote => {
            if input.is_remote {
                let card_y = cy;
                cy += 24.0;
                let host = input.remote_host_label.unwrap_or("remote server");
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: format!("Connected to {host}"),
                    bold: true,
                    muted: false,
                    danger: false,
                    scale: 0.88,
                });
                cy += 22.0;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, inner_w.min(200.0), row_h),
                    label: "Fit Remote PTY".to_string(),
                    target: ModalAction::FitRemotePty,
                    enabled: true,
                    active: true,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::FitRemotePty),
                    danger: false,
                    ui_icon: Some(UiIconId::Globe),
                });
                cy += row_h + pad;
                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                    title: Some("Remote Server".to_string()),
                });
            } else {
                // Card 1: Remote Access — Local 127.0.0.1 listen, Cloudflare URL, Password,
                // single Remote Access toggle, and Progress + Tunnel Log directly underneath.
                let card_y = cy;
                cy += 24.0;

                // 1. Local Listen Address (strictly 127.0.0.1 only) + editable Port
                let local_str = if let Some(addr) = input.remote_listening {
                    format!(
                        "Local Listen: http://{addr} ({} client(s))",
                        input.connected_clients
                    )
                } else if input.config.remote.enabled {
                    format!(
                        "Local Listen: http://127.0.0.1:{} (Starting...)",
                        input.config.remote.port
                    )
                } else {
                    format!(
                        "Local Listen: http://127.0.0.1:{} (Off)",
                        input.config.remote.port
                    )
                };
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: local_str,
                    bold: input.remote_listening.is_some(),
                    muted: input.remote_listening.is_none(),
                    danger: false,
                    scale: 0.84,
                });
                cy += 18.0;

                cy = push_labeled_field(
                    &mut scroll_labels,
                    &mut scroll_fields,
                    pad,
                    cy,
                    inner_w,
                    "Local Port (127.0.0.1, 1..=65535)",
                    SettingsFieldId::RemotePort,
                    fields,
                    input.hovered_target,
                    false,
                );
                cy += 6.0;

                // 2. Remote Cloudflare Listen Address + Copy URL
                let (public_text, public_muted) = match input.remote_tunnel {
                    RemoteTunnelState::Connected {
                        public_url,
                        edge_colo,
                        rtt_ms,
                    } => {
                        let mut line = format!("Cloudflare: {public_url}");
                        if let Some(colo) = edge_colo.as_deref().filter(|c| !c.is_empty()) {
                            line.push_str(&format!(" ({colo})"));
                        }
                        if let Some(rtt) = rtt_ms {
                            line.push_str(&format!(" \u{00B7} {rtt} ms"));
                        }
                        (line, false)
                    }
                    RemoteTunnelState::Reconnecting {
                        public_url: Some(url),
                        ..
                    } => (format!("Cloudflare: {url}"), true),
                    RemoteTunnelState::Connecting { detail, .. } if !detail.trim().is_empty() => {
                        (format!("Cloudflare: {detail}"), true)
                    }
                    RemoteTunnelState::Connecting { .. } => {
                        ("Cloudflare: Connecting...".to_string(), true)
                    }
                    RemoteTunnelState::Disabled
                    | RemoteTunnelState::Reconnecting {
                        public_url: None, ..
                    }
                    | RemoteTunnelState::Error { .. } => {
                        ("Cloudflare: \u{2014}".to_string(), true)
                    }
                };
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: public_text,
                    bold: matches!(input.remote_tunnel, RemoteTunnelState::Connected { .. }),
                    muted: public_muted,
                    danger: false,
                    scale: 0.84,
                });
                cy += 18.0;

                let has_public_url = match input.remote_tunnel {
                    RemoteTunnelState::Connected { public_url, .. } => !public_url.is_empty(),
                    RemoteTunnelState::Reconnecting {
                        public_url: Some(url),
                        ..
                    } => !url.is_empty(),
                    _ => false,
                };
                let has_active_password = !input.config.remote.password.is_empty();
                let copy_btn_w = ((inner_w - gap) * 0.5).max(0.0);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, copy_btn_w, row_h),
                    label: "Copy URL".to_string(),
                    target: ModalAction::CopyPublicUrl,
                    enabled: has_public_url,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyPublicUrl),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + copy_btn_w + gap, cy, copy_btn_w, row_h),
                    label: "Copy Token".to_string(),
                    target: ModalAction::CopyRemoteToken,
                    enabled: has_active_password,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyRemoteToken),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                });
                cy += row_h + 8.0;

                // 3. Current Password (Show/Hide + Regenerate)
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: "Current Password (min 12 chars)".to_string(),
                    bold: false,
                    muted: false,
                    danger: false,
                    scale: 0.84,
                });
                cy += 17.0;

                let pw_field_state = fields.remote_password.clone();
                let regen_w = 88.0_f32.min(inner_w * 0.28);
                let rev_w = 50.0_f32.min(inner_w * 0.18);
                let pw_field_w = (inner_w - rev_w - regen_w - 12.0).max(0.0);
                let field_h = 26.0_f32;
                let rev_act = ModalAction::TogglePasswordReveal;
                let reveal_button = Some(ModalButtonVisual {
                    rect: RectF::new(pad + pw_field_w + 6.0, cy, rev_w, field_h),
                    label: if pw_field_state.reveal_password {
                        "Hide".to_string()
                    } else {
                        "Show".to_string()
                    },
                    target: rev_act.clone(),
                    enabled: true,
                    active: pw_field_state.reveal_password,
                    hovered: is_modal_hovered(input.hovered_target, &rev_act),
                    danger: false,
                    ui_icon: None,
                });
                let pw_err_opt = pw_field_state.error.clone();
                scroll_fields.push(ModalTextFieldVisual {
                    rect: RectF::new(pad, cy, pw_field_w, field_h),
                    field: pw_field_state,
                    focused: fields.focused == Some(SettingsFieldId::RemotePassword),
                    target: ModalAction::FocusSettingsField(SettingsFieldId::RemotePassword),
                    reveal_button,
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + pw_field_w + 6.0 + rev_w + 6.0, cy, regen_w, field_h),
                    label: "Regenerate".to_string(),
                    target: ModalAction::RegenerateRemotePassword,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::RegenerateRemotePassword,
                    ),
                    danger: false,
                    ui_icon: None,
                });
                cy += field_h + 4.0;
                if let Some(err) = pw_err_opt {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: inner_w,
                        text: err,
                        bold: false,
                        muted: false,
                        danger: true,
                        scale: 0.8,
                    });
                    cy += 16.0;
                }
                cy += 6.0;

                // 4. Single Remote Access Toggle (starts/stops BOTH local 127.0.0.1 and Cloudflare)
                let toggle = ModalAction::ToggleRemoteEnabled;
                let show_retry = matches!(
                    input.remote_tunnel,
                    RemoteTunnelState::Reconnecting { .. } | RemoteTunnelState::Error { .. }
                );
                if show_retry {
                    let retry_w = 76.0_f32.min(inner_w * 0.28);
                    let toggle_w = (inner_w - retry_w - gap).max(0.0);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, toggle_w, row_h),
                        label: if input.config.remote.enabled {
                            "Remote Access: On".to_string()
                        } else {
                            "Remote Access: Off".to_string()
                        },
                        target: toggle.clone(),
                        enabled: true,
                        active: input.config.remote.enabled,
                        hovered: is_modal_hovered(input.hovered_target, &toggle),
                        danger: false,
                        ui_icon: Some(UiIconId::Globe),
                    });
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad + toggle_w + gap, cy, retry_w, row_h),
                        label: "Retry".to_string(),
                        target: ModalAction::RetryRemoteTunnel,
                        enabled: true,
                        active: true,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::RetryRemoteTunnel,
                        ),
                        danger: matches!(input.remote_tunnel, RemoteTunnelState::Error { .. }),
                        ui_icon: None,
                    });
                } else {
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, inner_w, row_h),
                        label: if input.config.remote.enabled {
                            "Remote Access: On".to_string()
                        } else {
                            "Remote Access: Off".to_string()
                        },
                        target: toggle.clone(),
                        enabled: true,
                        active: input.config.remote.enabled,
                        hovered: is_modal_hovered(input.hovered_target, &toggle),
                        danger: false,
                        ui_icon: Some(UiIconId::Globe),
                    });
                }
                cy += row_h + 8.0;

                // 5. Status + Progress Bar directly underneath the Remote Access button
                let (status_text, status_bold, status_muted, status_danger) =
                    match input.remote_tunnel {
                        RemoteTunnelState::Disabled => {
                            if input.config.remote.enabled {
                                ("Status: Starting local & Cloudflare...".to_string(), true, false, false)
                            } else {
                                ("Status: Off".to_string(), false, true, false)
                            }
                        }
                        RemoteTunnelState::Connecting {
                            stage,
                            progress_pct,
                            ..
                        } => (
                            format!(
                                "Status: {} ({progress_pct}%)",
                                tunnel_stage_label(*stage)
                            ),
                            true,
                            false,
                            false,
                        ),
                        RemoteTunnelState::Connected {
                            edge_colo, rtt_ms, ..
                        } => {
                            let mut s = match edge_colo.as_deref().filter(|c| !c.is_empty()) {
                                Some(colo) => format!("Status: Connected ({colo})"),
                                None => "Status: Connected".to_string(),
                            };
                            if let Some(rtt) = rtt_ms {
                                s.push_str(&format!(" \u{00B7} {rtt} ms"));
                            }
                            (s, true, false, false)
                        }
                        RemoteTunnelState::Reconnecting {
                            stage,
                            progress_pct,
                            attempt,
                            ..
                        } => (
                            format!(
                                "Status: Reconnecting (#{attempt}) \u{00B7} {} ({progress_pct}%)",
                                tunnel_stage_label(*stage)
                            ),
                            true,
                            false,
                            false,
                        ),
                        RemoteTunnelState::Error { .. } => {
                            ("Status: Error".to_string(), true, false, true)
                        }
                    };
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: status_text,
                    bold: status_bold,
                    muted: status_muted,
                    danger: status_danger,
                    scale: 0.82,
                });
                cy += 17.0;

                match input.remote_tunnel {
                    RemoteTunnelState::Disabled => {
                        if input.config.remote.enabled {
                            scroll_progress_bars.push(ModalProgressBarVisual {
                                rect: RectF::new(pad, cy, inner_w, 8.0),
                                progress: 0.05,
                                danger: false,
                                active: true,
                            });
                            cy += 8.0 + gap;
                        }
                    }
                    RemoteTunnelState::Connecting { progress_pct, .. } => {
                        scroll_progress_bars.push(ModalProgressBarVisual {
                            rect: RectF::new(pad, cy, inner_w, 8.0),
                            progress: (*progress_pct as f32 / 100.0).clamp(0.0, 1.0),
                            danger: false,
                            active: true,
                        });
                        cy += 8.0 + gap;
                    }
                    RemoteTunnelState::Connected { .. } => {
                        scroll_progress_bars.push(ModalProgressBarVisual {
                            rect: RectF::new(pad, cy, inner_w, 8.0),
                            progress: 1.0,
                            danger: false,
                            active: true,
                        });
                        cy += 8.0 + gap;
                    }
                    RemoteTunnelState::Reconnecting { progress_pct, .. } => {
                        scroll_progress_bars.push(ModalProgressBarVisual {
                            rect: RectF::new(pad, cy, inner_w, 8.0),
                            progress: (*progress_pct as f32 / 100.0).clamp(0.0, 1.0),
                            danger: false,
                            active: true,
                        });
                        cy += 8.0 + gap;
                    }
                    RemoteTunnelState::Error { .. } => {
                        scroll_progress_bars.push(ModalProgressBarVisual {
                            rect: RectF::new(pad, cy, inner_w, 8.0),
                            progress: 1.0,
                            danger: true,
                            active: false,
                        });
                        cy += 8.0 + gap;
                    }
                }

                match input.remote_tunnel {
                    RemoteTunnelState::Reconnecting { last_error, .. } => {
                        scroll_labels.push(ModalLabelVisual {
                            x: pad,
                            y: cy,
                            max_w: inner_w,
                            text: format!("Error: {last_error}"),
                            bold: false,
                            muted: false,
                            danger: true,
                            scale: 0.82,
                        });
                        cy += 18.0;
                    }
                    RemoteTunnelState::Error {
                        message,
                        retry_in_secs,
                    } => {
                        scroll_labels.push(ModalLabelVisual {
                            x: pad,
                            y: cy,
                            max_w: inner_w,
                            text: format!("Error: {message}"),
                            bold: false,
                            muted: false,
                            danger: true,
                            scale: 0.82,
                        });
                        cy += 18.0;
                        if let Some(secs) = retry_in_secs {
                            scroll_labels.push(ModalLabelVisual {
                                x: pad,
                                y: cy,
                                max_w: inner_w,
                                text: format!("Next auto-retry in {secs}s"),
                                bold: false,
                                muted: false,
                                danger: true,
                                scale: 0.80,
                            });
                            cy += 17.0;
                        }
                    }
                    _ => {}
                }

                cy += pad - gap;
                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                    title: Some("Remote Access".to_string()),
                });
                cy += 10.0;

                // Card 2: Tunnel Log (UTC) directly below Remote Access card
                let log_card_y = cy;
                let copy_log_w = 82.0_f32.min(inner_w * 0.4).max(0.0);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(
                        pad + (inner_w - copy_log_w).max(0.0),
                        log_card_y + 4.0,
                        copy_log_w,
                        20.0,
                    ),
                    label: "Copy Log".to_string(),
                    target: ModalAction::CopyTunnelLog,
                    enabled: !input.remote_tunnel_logs.is_empty(),
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyTunnelLog),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                });
                cy += 28.0;

                if input.remote_tunnel_logs.is_empty() {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: inner_w,
                        text: "No tunnel events yet.".to_string(),
                        bold: false,
                        muted: true,
                        danger: false,
                        scale: 0.80,
                    });
                    cy += 18.0;
                } else {
                    let start = input
                        .remote_tunnel_logs
                        .len()
                        .saturating_sub(MAX_VISIBLE_TUNNEL_LOG_LINES);
                    for entry in &input.remote_tunnel_logs[start..] {
                        let (bold, muted, danger) = match entry.level {
                            TunnelLogLevel::Info => (false, true, false),
                            TunnelLogLevel::Warn => (true, false, false),
                            TunnelLogLevel::Error => (false, false, true),
                        };
                        scroll_labels.push(ModalLabelVisual {
                            x: pad,
                            y: cy,
                            max_w: inner_w,
                            text: format_tunnel_log_entry(entry),
                            bold,
                            muted,
                            danger,
                            scale: 0.78,
                        });
                        cy += 16.0;
                    }
                }
                cy += pad - 2.0;

                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, log_card_y, content_w, cy - log_card_y),
                    title: Some("Tunnel Log (UTC)".to_string()),
                });
            }
        }
        SettingsCategory::Content => {
            let card_y = cy;
            cy += 24.0;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                "Search URL Template (must contain {query})",
                SettingsFieldId::ContentSearchUrlTemplate,
                fields,
                input.hovered_target,
                false,
            );
            cy += 4.0;
            let presets = [
                ("Google", "https://www.google.com/search?q={query}"),
                ("Bing", "https://www.bing.com/search?q={query}"),
                ("DuckDuckGo", "https://duckduckgo.com/?q={query}"),
                ("GitHub", "https://github.com/search?q={query}"),
            ];
            let pw = ((inner_w - gap * 3.0) / 4.0).max(0.0);
            for (i, (name, tpl)) in presets.iter().enumerate() {
                let act = ModalAction::SetSearchTemplatePreset((*tpl).to_string());
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (pw + gap), cy, pw, 22.0),
                    label: (*name).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: fields.content_search_url_template.text.trim() == *tpl,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                });
            }
            cy += 30.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: "URL Click Behavior".to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += 18.0;
            let modes = [
                (UrlClickMode::Smart, "Smart"),
                (UrlClickMode::Direct, "Direct"),
                (UrlClickMode::Modifier, "Modifier"),
            ];
            let mw = ((inner_w - gap * 2.0) / 3.0).max(0.0);
            for (i, (mode, label)) in modes.iter().enumerate() {
                let act = ModalAction::SetUrlClickMode(*mode);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (mw + gap), cy, mw, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.content.url_click_mode == *mode,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some("URL & Selection Search".to_string()),
            });
        }
    }

    let content_h = cy.max(0.0);
    let max_scroll = (content_h - scroll_viewport.h).max(0.0);
    let clamped_scroll = if raw_scroll_y.is_finite() {
        raw_scroll_y.clamp(0.0, max_scroll)
    } else {
        0.0
    };

    // Translate scrollable coordinates into window-space with clamped scroll_y applied.
    let ox = scroll_viewport.x;
    let oy = scroll_viewport.y - clamped_scroll;
    offset_scroll_elements(
        ox,
        oy,
        &mut scroll_cards,
        &mut scroll_labels,
        &mut scroll_buttons,
        &mut scroll_fields,
        &mut scroll_progress_bars,
    );

    // Footer bar: feedback notice + Save/Apply & Close buttons
    let foot_y = modal_rect.bottom() - footer_h;
    let btn_h = 26.0_f32.min((footer_h - 6.0).max(0.0));
    let btn_y = foot_y + (footer_h - btn_h) * 0.5;
    let save_w = 96.0_f32.min(modal_rect.w * 0.4);
    let close_w = 72.0_f32.min(modal_rect.w * 0.3);

    if let Some(fb) = save_feedback.or(input.status_message) {
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + 12.0,
            y: btn_y + 5.0,
            max_w: (modal_rect.w - save_w - close_w - 36.0).max(0.0),
            text: fb.to_string(),
            bold: false,
            muted: !fb.starts_with("Error") && !fb.contains("failed"),
            danger: fb.starts_with("Error") || fb.contains("failed") || fb.contains("Invalid"),
            scale: 0.82,
        });
    }

    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - save_w - close_w - 16.0,
            btn_y,
            close_w,
            btn_h,
        ),
        label: "Close".to_string(),
        target: ModalAction::Close,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::Close),
        danger: false,
        ui_icon: None,
    });
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - save_w - 10.0, btn_y, save_w, btn_h),
        label: "Apply / Save".to_string(),
        target: ModalAction::SaveSettings,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::SaveSettings),
        danger: false,
        ui_icon: None,
    });

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: if input.is_remote {
            "Settings (Remote)".to_string()
        } else {
            "Settings".to_string()
        },
        close_button,
        sidebar_rect,
        static_cards: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: Some(scroll_viewport),
        scroll_content_h: content_h,
        scroll_y: clamped_scroll,
        scroll_cards,
        scroll_labels,
        scroll_buttons,
        scroll_fields,
        scroll_progress_bars,
        scroll_swatches: Vec::new(),
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles: Vec::new(),
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
    }
}

#[allow(clippy::too_many_arguments)]
fn push_labeled_field(
    labels: &mut Vec<ModalLabelVisual>,
    fields_out: &mut Vec<ModalTextFieldVisual>,
    x: f32,
    mut y: f32,
    w: f32,
    label: &str,
    id: SettingsFieldId,
    fields: &SettingsFields,
    hovered_target: Option<&HitTarget>,
    has_reveal: bool,
) -> f32 {
    labels.push(ModalLabelVisual {
        x,
        y,
        max_w: w,
        text: label.to_string(),
        bold: false,
        muted: false,
        danger: false,
        scale: 0.84,
    });
    y += 17.0;

    let field_state = fields.get(id).clone();
    let rev_w = if has_reveal { 54.0_f32.min(w * 0.3) } else { 0.0 };
    let field_w = if has_reveal {
        (w - rev_w - 6.0).max(0.0)
    } else {
        w
    };
    let field_h = 26.0_f32;
    let reveal_button = has_reveal.then(|| {
        let act = ModalAction::TogglePasswordReveal;
        ModalButtonVisual {
            rect: RectF::new(x + field_w + 6.0, y, rev_w, field_h),
            label: if field_state.reveal_password {
                "Hide".to_string()
            } else {
                "Show".to_string()
            },
            target: act.clone(),
            enabled: true,
            active: field_state.reveal_password,
            hovered: is_modal_hovered(hovered_target, &act),
            danger: false,
            ui_icon: None,
        }
    });
    let err_opt = field_state.error.clone();
    fields_out.push(ModalTextFieldVisual {
        rect: RectF::new(x, y, field_w, field_h),
        field: field_state,
        focused: fields.focused == Some(id),
        target: ModalAction::FocusSettingsField(id),
        reveal_button,
    });
    y += field_h + 4.0;
    if let Some(err) = err_opt {
        labels.push(ModalLabelVisual {
            x,
            y,
            max_w: w,
            text: err,
            bold: false,
            muted: false,
            danger: true,
            scale: 0.8,
        });
        y += 16.0;
    }
    y
}

fn offset_scroll_elements(
    ox: f32,
    oy: f32,
    cards: &mut [ModalSectionCard],
    labels: &mut [ModalLabelVisual],
    buttons: &mut [ModalButtonVisual],
    fields: &mut [ModalTextFieldVisual],
    progress_bars: &mut [ModalProgressBarVisual],
) {
    for c in cards {
        c.rect.x += ox;
        c.rect.y += oy;
    }
    for l in labels {
        l.x += ox;
        l.y += oy;
    }
    for b in buttons {
        b.rect.x += ox;
        b.rect.y += oy;
    }
    for f in fields {
        f.rect.x += ox;
        f.rect.y += oy;
        if let Some(rev) = &mut f.reveal_button {
            rev.rect.x += ox;
            rev.rect.y += oy;
        }
    }
    for p in progress_bars {
        p.rect.x += ox;
        p.rect.y += oy;
    }
}

#[allow(clippy::too_many_arguments)]
fn build_theme_browser_modal(
    input: &ModalLayoutInput<'_>,
    search: &TextFieldState,
    search_focused: bool,
    filter: ThemeFilter,
    target_mode: ThemeTargetMode,
    raw_scroll_y: f32,
    preview_theme: &str,
    swatches: &[ThemeSwatchPreview],
) -> ModalLayout {
    let modal_rect = clamp_modal_rect(640.0, 480.0, input.win_w, input.win_h);
    let header_h = 32.0_f32.min(modal_rect.h);
    let footer_h = 36.0_f32.min((modal_rect.h - header_h).max(0.0));
    let pad = 10.0_f32;
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = 22.0_f32;
    let close_button = (modal_rect.w >= 40.0 && header_h >= 24.0).then(|| ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - close_sz - 8.0,
            modal_rect.y + (header_h - close_sz) * 0.5,
            close_sz,
            close_sz,
        ),
        label: String::new(),
        target: ModalAction::ThemeBrowserCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::ThemeBrowserCancel),
        danger: false,
        ui_icon: Some(UiIconId::Close),
    });

    let mut static_fields = Vec::new();
    let mut static_buttons = Vec::new();
    let mut y = modal_rect.y + header_h + 4.0;

    // Search field
    let search_h = 24.0_f32;
    static_fields.push(ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, y, inner_w, search_h),
        field: search.clone(),
        focused: search_focused,
        target: ModalAction::ThemeBrowserFocusSearch,
        reveal_button: None,
    });
    y += search_h + 6.0;

    // Filter + Target Mode bar
    let bar_h = 22.0_f32;
    let gap = 4.0_f32;
    let compact = inner_w < 420.0;
    let filters = [
        (ThemeFilter::All, "All"),
        (ThemeFilter::Dark, "Dark"),
        (ThemeFilter::Light, "Light"),
    ];
    let targets = [
        (ThemeTargetMode::Single, "Single"),
        (ThemeTargetMode::LightOnly, "Light"),
        (ThemeTargetMode::DarkOnly, "Dark"),
    ];

    if compact {
        let fw = ((inner_w - gap * 2.0) / 3.0).max(0.0);
        for (i, (f, lbl)) in filters.iter().enumerate() {
            let act = ModalAction::ThemeBrowserSetFilter(*f);
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad + (i as f32) * (fw + gap), y, fw, bar_h),
                label: (*lbl).to_string(),
                target: act.clone(),
                enabled: true,
                active: *f == filter,
                hovered: is_modal_hovered(input.hovered_target, &act),
                danger: false,
                ui_icon: None,
            });
        }
        y += bar_h + 4.0;
        for (i, (m, lbl)) in targets.iter().enumerate() {
            let act = ModalAction::ThemeBrowserSetTargetMode(*m);
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad + (i as f32) * (fw + gap), y, fw, bar_h),
                label: (*lbl).to_string(),
                target: act.clone(),
                enabled: true,
                active: *m == target_mode,
                hovered: is_modal_hovered(input.hovered_target, &act),
                danger: false,
                ui_icon: None,
            });
        }
        y += bar_h + 4.0;
    } else {
        let half = ((inner_w - 10.0) * 0.5).max(0.0);
        let fw = ((half - gap * 2.0) / 3.0).max(0.0);
        for (i, (f, lbl)) in filters.iter().enumerate() {
            let act = ModalAction::ThemeBrowserSetFilter(*f);
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad + (i as f32) * (fw + gap), y, fw, bar_h),
                label: (*lbl).to_string(),
                target: act.clone(),
                enabled: true,
                active: *f == filter,
                hovered: is_modal_hovered(input.hovered_target, &act),
                danger: false,
                ui_icon: None,
            });
        }
        let tx0 = modal_rect.x + pad + half + 10.0;
        for (i, (m, lbl)) in targets.iter().enumerate() {
            let act = ModalAction::ThemeBrowserSetTargetMode(*m);
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(tx0 + (i as f32) * (fw + gap), y, fw, bar_h),
                label: (*lbl).to_string(),
                target: act.clone(),
                enabled: true,
                active: *m == target_mode,
                hovered: is_modal_hovered(input.hovered_target, &act),
                danger: false,
                ui_icon: None,
            });
        }
        y += bar_h + 6.0;
    }

    let foot_y = modal_rect.bottom() - footer_h;
    let vp_h = (foot_y - y - 4.0).max(0.0);
    let scroll_viewport = RectF::new(modal_rect.x + pad, y, inner_w, vp_h);

    let query = search.text.trim().to_ascii_lowercase();
    let filtered: Vec<&ThemeSwatchPreview> = swatches
        .iter()
        .filter(|s| {
            let mode_ok = match filter {
                ThemeFilter::All => true,
                ThemeFilter::Dark => s.is_dark,
                ThemeFilter::Light => !s.is_dark,
            };
            let query_ok = query.is_empty() || s.name.to_ascii_lowercase().contains(&query);
            mode_ok && query_ok
        })
        .collect();

    let list_w = (scroll_viewport.w - 10.0).max(0.0);
    let cols: usize = if list_w >= 400.0 { 2 } else { 1 };
    let card_gap = 6.0_f32;
    let card_w = ((list_w - card_gap * (cols as f32 - 1.0)) / cols as f32).max(0.0);
    let card_h = 54.0_f32;

    let rows_count = filtered.len().div_ceil(cols);
    let content_h = if rows_count == 0 {
        28.0
    } else {
        (rows_count as f32) * card_h + ((rows_count.saturating_sub(1)) as f32) * card_gap
    };
    let max_scroll = (content_h - scroll_viewport.h).max(0.0);
    let clamped_scroll = if raw_scroll_y.is_finite() {
        raw_scroll_y.clamp(0.0, max_scroll)
    } else {
        0.0
    };

    let mut scroll_swatches = Vec::with_capacity(filtered.len());
    for (idx, sw) in filtered.iter().enumerate() {
        let r = idx / cols;
        let c = idx % cols;
        let sx = scroll_viewport.x + (c as f32) * (card_w + card_gap);
        let sy = scroll_viewport.y + (r as f32) * (card_h + card_gap) - clamped_scroll;
        let act = ModalAction::ThemeBrowserSelectPreview(sw.name.clone());
        let selected = preview_theme == sw.name
            || preview_theme.contains(&format!(":{}", sw.name));
        scroll_swatches.push(ModalSwatchCardVisual {
            rect: RectF::new(sx, sy, card_w, card_h),
            swatch: (*sw).clone(),
            selected,
            hovered: is_modal_hovered(input.hovered_target, &act),
            target: act,
        });
    }

    // Footer buttons
    let btn_h = 26.0_f32.min((footer_h - 6.0).max(0.0));
    let btn_y = foot_y + (footer_h - btn_h) * 0.5;
    let btn_w = 84.0_f32.min(modal_rect.w * 0.35);
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - btn_w * 2.0 - 16.0,
            btn_y,
            btn_w,
            btn_h,
        ),
        label: "Cancel".to_string(),
        target: ModalAction::ThemeBrowserCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::ThemeBrowserCancel),
        danger: false,
        ui_icon: None,
    });
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - btn_w - 10.0, btn_y, btn_w, btn_h),
        label: "Apply".to_string(),
        target: ModalAction::ThemeBrowserConfirm,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::ThemeBrowserConfirm),
        danger: false,
        ui_icon: None,
    });

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: "Themes".to_string(),
        close_button,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_labels: Vec::new(),
        static_buttons,
        static_fields,
        scroll_viewport: Some(scroll_viewport),
        scroll_content_h: content_h,
        scroll_y: clamped_scroll,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches,
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles: Vec::new(),
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_font_browser_modal(
    input: &ModalLayoutInput<'_>,
    search: &TextFieldState,
    search_focused: bool,
    raw_scroll_y: f32,
    available_fonts: &[String],
    preview_font: &str,
) -> ModalLayout {
    let modal_rect = clamp_modal_rect(640.0, 440.0, input.win_w, input.win_h);
    let header_h = 32.0_f32.min(modal_rect.h);
    let footer_h = 36.0_f32.min((modal_rect.h - header_h).max(0.0));
    let pad = 10.0_f32;
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = 22.0_f32;
    let close_button = (modal_rect.w >= 40.0 && header_h >= 24.0).then(|| ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - close_sz - 8.0,
            modal_rect.y + (header_h - close_sz) * 0.5,
            close_sz,
            close_sz,
        ),
        label: String::new(),
        target: ModalAction::FontBrowserCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontBrowserCancel),
        danger: false,
        ui_icon: Some(UiIconId::Close),
    });

    let mut static_fields = Vec::new();
    let mut static_buttons = Vec::new();
    let mut y = modal_rect.y + header_h + 4.0;

    let search_h = 24.0_f32;
    static_fields.push(ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, y, inner_w, search_h),
        field: search.clone(),
        focused: search_focused,
        target: ModalAction::FontBrowserFocusSearch,
        reveal_button: None,
    });
    y += search_h + 6.0;

    let foot_y = modal_rect.bottom() - footer_h;
    let body_h = (foot_y - y - 4.0).max(0.0);
    let split = inner_w >= 420.0;
    let (scroll_viewport, font_preview_rect) = if split {
        let left_w = (inner_w * 0.45).max(120.0);
        let right_x = modal_rect.x + pad + left_w + 8.0;
        let right_w = (inner_w - left_w - 8.0).max(0.0);
        (
            RectF::new(modal_rect.x + pad, y, left_w, body_h),
            Some(RectF::new(right_x, y, right_w, body_h)),
        )
    } else {
        (RectF::new(modal_rect.x + pad, y, inner_w, body_h), None)
    };

    let query = search.text.trim().to_ascii_lowercase();
    let filtered: Vec<&String> = available_fonts
        .iter()
        .filter(|name| query.is_empty() || name.to_ascii_lowercase().contains(&query))
        .collect();

    let row_h = 26.0_f32;
    let gap = 4.0_f32;
    let content_h = if filtered.is_empty() {
        28.0
    } else {
        (filtered.len() as f32) * row_h + ((filtered.len().saturating_sub(1)) as f32) * gap
    };
    let max_scroll = (content_h - scroll_viewport.h).max(0.0);
    let clamped_scroll = if raw_scroll_y.is_finite() {
        raw_scroll_y.clamp(0.0, max_scroll)
    } else {
        0.0
    };

    let row_w = (scroll_viewport.w - 10.0).max(0.0);
    let mut scroll_font_rows = Vec::with_capacity(filtered.len());
    for (idx, font_name) in filtered.iter().enumerate() {
        let ry = scroll_viewport.y + (idx as f32) * (row_h + gap) - clamped_scroll;
        let act = ModalAction::FontBrowserSelectPreview((*font_name).clone());
        scroll_font_rows.push(ModalFontRowVisual {
            rect: RectF::new(scroll_viewport.x, ry, row_w, row_h),
            font_name: (*font_name).clone(),
            selected: font_name.as_str() == preview_font,
            hovered: is_modal_hovered(input.hovered_target, &act),
            target: act,
        });
    }

    let btn_h = 26.0_f32.min((footer_h - 6.0).max(0.0));
    let btn_y = foot_y + (footer_h - btn_h) * 0.5;
    let btn_w = 84.0_f32.min(modal_rect.w * 0.35);
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - btn_w * 2.0 - 16.0,
            btn_y,
            btn_w,
            btn_h,
        ),
        label: "Cancel".to_string(),
        target: ModalAction::FontBrowserCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontBrowserCancel),
        danger: false,
        ui_icon: None,
    });
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - btn_w - 10.0, btn_y, btn_w, btn_h),
        label: "Apply".to_string(),
        target: ModalAction::FontBrowserConfirm,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontBrowserConfirm),
        danger: false,
        ui_icon: None,
    });

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: "Fonts".to_string(),
        close_button,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_labels: Vec::new(),
        static_buttons,
        static_fields,
        scroll_viewport: Some(scroll_viewport),
        scroll_content_h: content_h,
        scroll_y: clamped_scroll,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows,
        scroll_icon_tiles: Vec::new(),
        font_preview_rect,
        font_preview_name: Some(preview_font.to_string()),
        font_preview_size: input.config.font_size,
    }
}

fn build_workspace_rename_modal(
    input: &ModalLayoutInput<'_>,
    field: &TextFieldState,
) -> ModalLayout {
    let modal_rect = clamp_modal_rect(400.0, 168.0, input.win_w, input.win_h);
    let pad = 12.0_f32;
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let static_labels = vec![ModalLabelVisual {
        x: modal_rect.x + pad,
        y: modal_rect.y + 38.0,
        max_w: inner_w,
        text: "Leave blank for an unnamed workspace:".to_string(),
        bold: false,
        muted: true,
        danger: false,
        scale: 0.85,
    }];
    let static_fields = vec![ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, modal_rect.y + 62.0, inner_w, 28.0),
        field: field.clone(),
        focused: true,
        target: ModalAction::WorkspaceRenameFocusField,
        reveal_button: None,
    }];

    let btn_h = 28.0_f32;
    let btn_w = 88.0_f32.min((inner_w - 8.0) * 0.5).max(0.0);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + 96.0);
    let static_buttons = vec![
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - btn_w * 2.0 - 20.0, btn_y, btn_w, btn_h),
            label: "Cancel".to_string(),
            target: ModalAction::WorkspaceRenameCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceRenameCancel),
            danger: false,
            ui_icon: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - btn_w - 12.0, btn_y, btn_w, btn_h),
            label: "Save".to_string(),
            target: ModalAction::WorkspaceRenameConfirm,
            enabled: true,
            active: true,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceRenameConfirm),
            danger: false,
            ui_icon: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: true,
        modal_rect,
        title: "Rename Workspace".to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_labels,
        static_buttons,
        static_fields,
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles: Vec::new(),
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
    }
}

fn format_workspace_icon_caption(meta: &dorat_core::icons::WorkspaceIconMeta) -> String {
    if meta.id == DEFAULT_WORKSPACE_ICON_ID {
        format!("Icon: {} \u{00B7} {} (Default)", meta.label, meta.category)
    } else {
        format!("Icon: {} \u{00B7} {}", meta.label, meta.category)
    }
}

fn build_workspace_icon_picker_modal(
    input: &ModalLayoutInput<'_>,
    workspace_id: &str,
    workspace_name: &str,
    current_icon: &str,
    raw_scroll_y: f32,
) -> ModalLayout {
    let modal_rect = clamp_modal_rect(404.0, 468.0, input.win_w, input.win_h);
    let pad = 12.0_f32;
    let header_h = 34.0_f32.min(modal_rect.h);
    let caption_h = 22.0_f32;
    let footer_h = 40.0_f32.min((modal_rect.h - header_h).max(0.0));
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = 22.0_f32;
    let close_button = (modal_rect.w >= 40.0 && header_h >= 24.0).then(|| ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - close_sz - 8.0,
            modal_rect.y + (header_h - close_sz) * 0.5,
            close_sz,
            close_sz,
        ),
        label: String::new(),
        target: ModalAction::WorkspaceIconPickerCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceIconPickerCancel),
        danger: false,
        ui_icon: Some(UiIconId::Close),
    });

    let current_meta = resolve_workspace_icon(current_icon);
    let hovered_meta = match input.hovered_target {
        Some(HitTarget::ModalItem(ModalAction::WorkspaceIconPickerSelect(hid, icon_id)))
            if hid == workspace_id =>
        {
            Some(resolve_workspace_icon(icon_id))
        }
        _ => None,
    };
    let active_meta = hovered_meta.unwrap_or(current_meta);

    let static_labels = vec![ModalLabelVisual {
        x: modal_rect.x + pad,
        y: modal_rect.y + header_h + 6.0,
        max_w: inner_w,
        text: format_workspace_icon_caption(active_meta),
        bold: false,
        muted: true,
        danger: false,
        scale: 0.84,
    }];

    let vp_y = modal_rect.y + header_h + caption_h + 6.0;
    let vp_bottom = (modal_rect.bottom() - footer_h).max(vp_y);
    let vp = RectF::new(
        modal_rect.x + pad,
        vp_y,
        inner_w,
        (vp_bottom - vp_y).max(0.0),
    );

    let grid_cols: usize = if vp.w >= 260.0 { 8 } else { 4 };
    let tile_gap = 6.0_f32;
    let scrollbar_reserve = 8.0_f32;
    let grid_w = (vp.w - scrollbar_reserve).max(40.0);
    let tile_sz = ((grid_w - tile_gap * (grid_cols as f32 - 1.0)) / grid_cols as f32).clamp(24.0, 38.0);
    let total_grid_w = (grid_cols as f32) * tile_sz + (grid_cols.saturating_sub(1) as f32) * tile_gap;
    let grid_x0 = vp.x + ((grid_w - total_grid_w) * 0.5).max(0.0);
    let grid_rows = WORKSPACE_ICONS.len().div_ceil(grid_cols);
    let scroll_content_h =
        4.0 + (grid_rows as f32) * tile_sz + (grid_rows.saturating_sub(1) as f32) * tile_gap + 4.0;

    let max_scroll = (scroll_content_h - vp.h).max(0.0);
    let clamped_scroll = if raw_scroll_y.is_finite() {
        raw_scroll_y.clamp(0.0, max_scroll)
    } else {
        0.0
    };

    let mut scroll_icon_tiles = Vec::with_capacity(WORKSPACE_ICONS.len());
    for (idx, meta) in WORKSPACE_ICONS.iter().enumerate() {
        let row_i = idx / grid_cols;
        let col_i = idx % grid_cols;
        let tx = grid_x0 + (col_i as f32) * (tile_sz + tile_gap);
        let ty = vp.y + 4.0 + (row_i as f32) * (tile_sz + tile_gap) - clamped_scroll;
        let target = ModalAction::WorkspaceIconPickerSelect(
            workspace_id.to_string(),
            meta.id.to_string(),
        );
        scroll_icon_tiles.push(ModalIconTileVisual {
            rect: RectF::new(tx, ty, tile_sz, tile_sz),
            icon_index: meta.index,
            label: meta.label.to_string(),
            category: meta.category.to_string(),
            selected: current_meta.id == meta.id,
            hovered: is_modal_hovered(input.hovered_target, &target),
            target,
        });
    }

    let btn_h = 26.0_f32;
    let btn_w = 88.0_f32.min(inner_w).max(0.0);
    let btn_y = (modal_rect.bottom() - btn_h - 8.0).max(vp.bottom() + 4.0);
    let static_buttons = vec![ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - btn_w - 12.0, btn_y, btn_w, btn_h),
        label: "Cancel".to_string(),
        target: ModalAction::WorkspaceIconPickerCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceIconPickerCancel),
        danger: false,
        ui_icon: None,
    }];

    let title = if workspace_name.trim().is_empty() || workspace_name == "(Unnamed)" {
        "Choose Workspace Icon".to_string()
    } else {
        format!("Choose Icon \u{2014} {workspace_name}")
    };

    ModalLayout {
        backdrop_dismissible: true,
        modal_rect,
        title,
        close_button,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: Some(vp),
        scroll_content_h,
        scroll_y: clamped_scroll,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles,
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
    }
}

/// Wraps modal prose to fit inside `max_w` logical points using the same glyph advance
/// model as `render_scene::emit_scrolled_ui_text` (`7.5 * scale * span`).
fn wrap_modal_text(text: &str, max_w: f32, scale: f32) -> Vec<String> {
    let advance = (7.5 * scale).max(1.0);
    if max_w <= advance || text.is_empty() {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![text.to_string()]
        };
    }

    let char_w = |ch: char| -> f32 {
        advance * if is_wide_ui_char(ch) { 2.0 } else { 1.0 }
    };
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

fn build_confirm_delete_workspace_modal(
    input: &ModalLayoutInput<'_>,
    workspace_id: &str,
    workspace_name: &str,
) -> ModalLayout {
    let desired_w = 400.0_f32;
    let pad = 12.0_f32;
    let scale = 0.9_f32;
    let line_h = 20.0_f32;
    let btn_h = 28.0_f32;

    let preview_w = clamp_modal_rect(desired_w, 156.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let message = format!("Delete empty workspace \"{workspace_name}\"?");
    let wrapped = wrap_modal_text(&message, preview_inner_w, scale);
    let needed_h = (44.0 + (wrapped.len().max(1) as f32) * line_h + 16.0 + btn_h + 12.0).max(156.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_w = 96.0_f32.min((inner_w - 8.0) * 0.5).max(0.0);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + 76.0);

    let mut static_labels = Vec::with_capacity(wrapped.len());
    for (idx, line) in wrapped.into_iter().enumerate() {
        let y = modal_rect.y + 44.0 + (idx as f32) * line_h;
        if idx > 0 && y + 16.0 > btn_y - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: false,
            scale,
        });
    }

    let confirm_act = ModalAction::DeleteWorkspaceConfirm(workspace_id.to_string());
    let static_buttons = vec![
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - btn_w * 2.0 - 20.0, btn_y, btn_w, btn_h),
            label: "Cancel".to_string(),
            target: ModalAction::DeleteWorkspaceCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::DeleteWorkspaceCancel),
            danger: false,
            ui_icon: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - btn_w - 12.0, btn_y, btn_w, btn_h),
            label: "Delete".to_string(),
            target: confirm_act.clone(),
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &confirm_act),
            danger: true,
            ui_icon: Some(UiIconId::Trash),
        },
    ];

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: "Delete Workspace".to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles: Vec::new(),
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
    }
}

fn build_confirm_quit_modal(input: &ModalLayoutInput<'_>, remaining_secs: u8) -> ModalLayout {
    let desired_w = 460.0_f32;
    let pad = 12.0_f32;
    let gap = 8.0_f32;
    let btn_h = 28.0_f32;
    let primary_scale = 0.9_f32;
    let secondary_scale = 0.82_f32;
    let primary_lh = 20.0_f32;
    let secondary_lh = 18.0_f32;
    let rem = remaining_secs.max(1);

    let preview_w = clamp_modal_rect(desired_w, 176.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let stacked_buttons = preview_inner_w < 340.0;
    let buttons_block_h = if stacked_buttons {
        btn_h * 2.0 + gap
    } else {
        btn_h
    };
    let primary_lines = wrap_modal_text(
        "Stop the background dorat server when quitting?",
        preview_inner_w,
        primary_scale,
    );
    let secondary_text = format!(
        "Default keeps the server & live tabs running. Continuing in {rem}s..."
    );
    let secondary_lines = wrap_modal_text(&secondary_text, preview_inner_w, secondary_scale);
    let body_h = (primary_lines.len().max(1) as f32) * primary_lh
        + 4.0
        + (secondary_lines.len().max(1) as f32) * secondary_lh;
    let needed_h = (42.0 + body_h + 16.0 + buttons_block_h + 12.0).max(168.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_block_top = (modal_rect.bottom() - buttons_block_h - 12.0).max(modal_rect.y + 88.0);

    let mut static_labels = Vec::with_capacity(primary_lines.len() + secondary_lines.len());
    let mut y = modal_rect.y + 42.0;
    for (idx, line) in primary_lines.into_iter().enumerate() {
        if idx > 0 && y + 16.0 > btn_block_top - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: false,
            scale: primary_scale,
        });
        y += primary_lh;
    }
    y += 4.0;
    for line in secondary_lines {
        if y + 15.0 > btn_block_top - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: true,
            danger: false,
            scale: secondary_scale,
        });
        y += secondary_lh;
    }

    let keep_label = format!("Keep Server & Quit ({rem}s)");
    let static_buttons = if stacked_buttons {
        let half_w = ((inner_w - gap) * 0.5).max(0.0);
        let row2_y = btn_block_top + btn_h + gap;
        vec![
            ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad, btn_block_top, inner_w, btn_h),
                label: keep_label,
                target: ModalAction::QuitKeepServerConfirm,
                enabled: true,
                active: true,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitKeepServerConfirm),
                danger: false,
                ui_icon: None,
            },
            ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad, row2_y, half_w, btn_h),
                label: "Cancel".to_string(),
                target: ModalAction::QuitCancel,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitCancel),
                danger: false,
                ui_icon: None,
            },
            ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad + half_w + gap, row2_y, half_w, btn_h),
                label: "Stop Server & Quit".to_string(),
                target: ModalAction::QuitAndStopServerConfirm,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(
                    input.hovered_target,
                    &ModalAction::QuitAndStopServerConfirm,
                ),
                danger: true,
                ui_icon: None,
            },
        ]
    } else {
        let cancel_w = 72.0_f32;
        let stop_w = 142.0_f32;
        let keep_w = (inner_w - cancel_w - stop_w - gap * 2.0).max(120.0);
        let x0 = modal_rect.x + pad;
        let x1 = x0 + cancel_w + gap;
        let x2 = x1 + stop_w + gap;
        vec![
            ModalButtonVisual {
                rect: RectF::new(x0, btn_block_top, cancel_w, btn_h),
                label: "Cancel".to_string(),
                target: ModalAction::QuitCancel,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitCancel),
                danger: false,
                ui_icon: None,
            },
            ModalButtonVisual {
                rect: RectF::new(x1, btn_block_top, stop_w, btn_h),
                label: "Stop Server & Quit".to_string(),
                target: ModalAction::QuitAndStopServerConfirm,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(
                    input.hovered_target,
                    &ModalAction::QuitAndStopServerConfirm,
                ),
                danger: true,
                ui_icon: None,
            },
            ModalButtonVisual {
                rect: RectF::new(x2, btn_block_top, keep_w, btn_h),
                label: keep_label,
                target: ModalAction::QuitKeepServerConfirm,
                enabled: true,
                active: true,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitKeepServerConfirm),
                danger: false,
                ui_icon: None,
            },
        ]
    };

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: "Quit Dorat".to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles: Vec::new(),
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
    }
}

fn build_confirm_quit_stop_server_modal(input: &ModalLayoutInput<'_>) -> ModalLayout {
    let desired_w = 420.0_f32;
    let pad = 12.0_f32;
    let btn_h = 28.0_f32;
    let primary_scale = 0.9_f32;
    let secondary_scale = 0.82_f32;
    let primary_lh = 20.0_f32;
    let secondary_lh = 18.0_f32;

    let preview_w = clamp_modal_rect(desired_w, 164.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let primary_lines = wrap_modal_text(
        "Stop the local dorat server and close all live tabs?",
        preview_inner_w,
        primary_scale,
    );
    let secondary_lines = wrap_modal_text(
        "Running shell processes in all workspaces will terminate.",
        preview_inner_w,
        secondary_scale,
    );
    let body_h = (primary_lines.len().max(1) as f32) * primary_lh
        + 4.0
        + (secondary_lines.len().max(1) as f32) * secondary_lh;
    let needed_h = (42.0 + body_h + 16.0 + btn_h + 12.0).max(164.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_w = 112.0_f32.min((inner_w - 8.0) * 0.5).max(0.0);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + 92.0);

    let mut static_labels = Vec::with_capacity(primary_lines.len() + secondary_lines.len());
    let mut y = modal_rect.y + 42.0;
    for (idx, line) in primary_lines.into_iter().enumerate() {
        if idx > 0 && y + 16.0 > btn_y - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: false,
            scale: primary_scale,
        });
        y += primary_lh;
    }
    y += 4.0;
    for line in secondary_lines {
        if y + 15.0 > btn_y - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: true,
            danger: false,
            scale: secondary_scale,
        });
        y += secondary_lh;
    }

    let static_buttons = vec![
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - btn_w * 2.0 - 20.0, btn_y, btn_w, btn_h),
            label: "Cancel".to_string(),
            target: ModalAction::QuitStopServerCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitStopServerCancel),
            danger: false,
            ui_icon: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - btn_w - 12.0, btn_y, btn_w, btn_h),
            label: "Stop & Quit".to_string(),
            target: ModalAction::QuitStopServerConfirm,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitStopServerConfirm),
            danger: true,
            ui_icon: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: "Quit & Stop Server".to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles: Vec::new(),
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
    }
}

fn build_notice_modal(input: &ModalLayoutInput<'_>, title: &str, message: &str) -> ModalLayout {
    let desired_w = 400.0_f32;
    let pad = 12.0_f32;
    let scale = 0.88_f32;
    let line_h = 20.0_f32;
    let btn_h = 28.0_f32;

    let preview_w = clamp_modal_rect(desired_w, 156.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let wrapped = wrap_modal_text(message, preview_inner_w, scale);
    let needed_h = (44.0 + (wrapped.len().max(1) as f32) * line_h + 16.0 + btn_h + 12.0).max(156.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_w = 84.0_f32.min(inner_w).max(0.0);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + 76.0);

    let mut static_labels = Vec::with_capacity(wrapped.len());
    for (idx, line) in wrapped.into_iter().enumerate() {
        let y = modal_rect.y + 44.0 + (idx as f32) * line_h;
        if idx > 0 && y + 16.0 > btn_y - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: false,
            scale,
        });
    }

    let static_buttons = vec![ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - btn_w - 12.0, btn_y, btn_w, btn_h),
        label: "OK".to_string(),
        target: ModalAction::DismissNotice,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::DismissNotice),
        danger: false,
        ui_icon: None,
    }];

    ModalLayout {
        backdrop_dismissible: true,
        modal_rect,
        title: title.to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles: Vec::new(),
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
    }
}
