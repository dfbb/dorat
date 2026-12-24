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
use dorat_core::builtin_themes::{curated_builtin_theme_rank, is_curated_builtin_theme};
use dorat_core::config::{
    Config, ConfigPatch, ConfirmCloseTabMode, CursorBlinkMode, CursorStyleConfig, MAX_FONT_SIZE,
    MAX_HISTORY_SCREEN_MAX_LINES, MAX_HISTORY_SHELL_MAX_ENTRIES, MAX_OPACITY,
    MAX_SCROLLBACK_MAX_BYTES, MAX_UI_FONT_SIZE, MIN_FONT_SIZE, MIN_OPACITY, MIN_UI_FONT_SIZE,
    NotificationPolicy, PowerSavingMode, TaskFamily, UrlClickMode, is_bundled_font_name,
    is_valid_search_url_template,
};
use dorat_core::i18n::{Language, LanguagePreference, StrKey, t, tf};
use dorat_core::icons::{
    DEFAULT_WORKSPACE_ICON_ID, UiIconId, WORKSPACE_ICONS, resolve_workspace_icon,
};
use dorat_core::keybindings::{KeyActionId, KeyBinding};
use dorat_core::power::PowerTier;
use dorat_core::protocol::{
    RemoteTunnelState, TunnelLogEntry, TunnelLogLevel, TunnelProvider, TunnelStage,
};
use dorat_core::security::MIN_REMOTE_PASSWORD_LEN;
use dorat_core::theme::resolve_themes_batch;
use dorat_core::workspace::{CloseTabGuardInfo, TabAgentStatus, TabId, Workspace, WorkspaceId};

use crate::chrome::{HitTarget, RectF, UiMetrics};
use crate::render_scene::IconAtlasKind;
use std::borrow::Cow;
use crate::render_scene::UiFontMetrics;
use crate::text_field::TextFieldState;
use crate::transport::RemoteConnectStage;

/// Seven macOS System Settings sidebar categories covering every `config.toml` option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SettingsCategory {
    #[default]
    Appearance,
    Terminal,
    History,
    Keybindings,
    Remote,
    Ssh,
    Content,
}

impl SettingsCategory {
    pub const ALL: [SettingsCategory; 7] = [
        Self::Appearance,
        Self::Terminal,
        Self::History,
        Self::Keybindings,
        Self::Remote,
        Self::Ssh,
        Self::Content,
    ];

    pub const fn label(self) -> &'static str {
        self.label_localized(Language::En)
    }

    pub const fn label_localized(self, lang: Language) -> &'static str {
        match self {
            Self::Appearance => t(lang, StrKey::SettingsCatAppearance),
            Self::Terminal => t(lang, StrKey::SettingsCatTerminal),
            Self::History => t(lang, StrKey::SettingsCatHistory),
            Self::Keybindings => t(lang, StrKey::SettingsCatKeybindings),
            Self::Remote => t(lang, StrKey::SettingsCatRemote),
            Self::Ssh => t(lang, StrKey::SettingsCatSsh),
            Self::Content => t(lang, StrKey::SettingsCatContent),
        }
    }

    pub const fn short_label(self) -> &'static str {
        self.short_label_localized(Language::En)
    }

    pub const fn short_label_localized(self, lang: Language) -> &'static str {
        match self {
            Self::Appearance => t(lang, StrKey::SettingsCatAppearanceShort),
            Self::Terminal => t(lang, StrKey::SettingsCatTerminalShort),
            Self::History => t(lang, StrKey::SettingsCatHistoryShort),
            Self::Keybindings => t(lang, StrKey::SettingsCatKeybindingsShort),
            Self::Remote => t(lang, StrKey::SettingsCatRemoteShort),
            Self::Ssh => t(lang, StrKey::SettingsCatSshShort),
            Self::Content => t(lang, StrKey::SettingsCatContentShort),
        }
    }

    pub const fn icon(self) -> UiIconId {
        match self {
            Self::Appearance => UiIconId::Theme,
            Self::Terminal => UiIconId::Font,
            Self::History => UiIconId::History,
            Self::Keybindings => UiIconId::Keyboard,
            Self::Remote => UiIconId::Globe,
            Self::Ssh => UiIconId::ExternalLink,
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
    SshHostTitle,
    SshHostCommand,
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
            SettingsCategory::Ssh => &[Self::SshHostTitle, Self::SshHostCommand],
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
    pub ssh_host_title: TextFieldState,
    pub ssh_host_command: TextFieldState,
    pub editing_ssh_index: Option<usize>,
    pub content_search_url_template: TextFieldState,
    pub focused: Option<SettingsFieldId>,
}

impl SettingsFields {
    pub fn from_config(cfg: &Config) -> Self {
        Self::from_config_localized(cfg, cfg.resolved_language())
    }

    pub fn from_config_localized(cfg: &Config, lang: Language) -> Self {
        let mb = cfg.scrollback_max_bytes / (1024 * 1024);
        let scrollback_mb_initial = mb.to_string();
        let min_pw = MIN_REMOTE_PASSWORD_LEN.to_string();
        Self {
            shell: TextFieldState::new(cfg.shell.as_deref().unwrap_or(""))
                .with_placeholder(t(lang, StrKey::SettingsDefaultShellPlaceholder)),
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
                .with_placeholder(tf(
                    lang,
                    StrKey::SettingsRemotePasswordPlaceholder,
                    &[("min", &min_pw)],
                )),
            remote_port: TextFieldState::new(cfg.remote.port.to_string()).with_placeholder("31577"),
            ssh_host_title: TextFieldState::new("")
                .with_placeholder(t(lang, StrKey::SettingsSshTitlePlaceholder)),
            ssh_host_command: TextFieldState::new("")
                .with_placeholder(t(lang, StrKey::SettingsSshCommandPlaceholder)),
            editing_ssh_index: None,
            content_search_url_template: TextFieldState::new(&cfg.content.search_url_template)
                .with_placeholder("https://www.google.com/search?q={query}"),
            focused: None,
        }
    }

    pub fn refresh_placeholders(&mut self, lang: Language) {
        let min_pw = MIN_REMOTE_PASSWORD_LEN.to_string();
        self.shell.placeholder = t(lang, StrKey::SettingsDefaultShellPlaceholder).to_string();
        self.remote_password.placeholder = tf(
            lang,
            StrKey::SettingsRemotePasswordPlaceholder,
            &[("min", &min_pw)],
        );
        self.ssh_host_title.placeholder =
            t(lang, StrKey::SettingsSshTitlePlaceholder).to_string();
        self.ssh_host_command.placeholder =
            t(lang, StrKey::SettingsSshCommandPlaceholder).to_string();
    }

    pub fn reset_ssh_form(&mut self, lang: Language) {
        self.ssh_host_title =
            TextFieldState::new("").with_placeholder(t(lang, StrKey::SettingsSshTitlePlaceholder));
        self.ssh_host_command = TextFieldState::new("")
            .with_placeholder(t(lang, StrKey::SettingsSshCommandPlaceholder));
        self.editing_ssh_index = None;
        if matches!(
            self.focused,
            Some(SettingsFieldId::SshHostTitle | SettingsFieldId::SshHostCommand)
        ) {
            self.focused = None;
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
            SettingsFieldId::SshHostTitle => &self.ssh_host_title,
            SettingsFieldId::SshHostCommand => &self.ssh_host_command,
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
            SettingsFieldId::SshHostTitle => &mut self.ssh_host_title,
            SettingsFieldId::SshHostCommand => &mut self.ssh_host_command,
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
        let lang = current.resolved_language();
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
                _ => {
                    let max_mb = (MAX_SCROLLBACK_MAX_BYTES / (1024 * 1024)).to_string();
                    record_err(
                        &mut self.scrollback_mb,
                        tf(lang, StrKey::ValidationScrollbackRange, &[("max", &max_mb)]),
                    );
                }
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
            _ => {
                let max_str = MAX_HISTORY_SCREEN_MAX_LINES.to_string();
                record_err(
                    &mut self.history_screen_max_lines,
                    tf(lang, StrKey::ValidationRange, &[("max", &max_str)]),
                );
            }
        }

        // 4. History shell max entries
        self.history_shell_max_entries.set_error(None);
        match self.history_shell_max_entries.text.trim().parse::<usize>() {
            Ok(entries) if entries <= MAX_HISTORY_SHELL_MAX_ENTRIES => {
                if entries != current.history.shell_max_entries {
                    patches.push(ConfigPatch::HistoryShellMaxEntries(entries));
                }
            }
            _ => {
                let max_str = MAX_HISTORY_SHELL_MAX_ENTRIES.to_string();
                record_err(
                    &mut self.history_shell_max_entries,
                    tf(lang, StrKey::ValidationRange, &[("max", &max_str)]),
                );
            }
        }

        // 5. Remote settings (local client only: 127.0.0.1 port + password)
        if !is_remote {
            self.remote_password.set_error(None);
            let pw = &self.remote_password.text;
            if !pw.is_empty() && pw.chars().count() < MIN_REMOTE_PASSWORD_LEN {
                let min_str = MIN_REMOTE_PASSWORD_LEN.to_string();
                record_err(
                    &mut self.remote_password,
                    tf(lang, StrKey::ValidationPasswordLength, &[("min", &min_str)]),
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
                _ => record_err(
                    &mut self.remote_port,
                    t(lang, StrKey::ValidationPortRange).to_string(),
                ),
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
                t(lang, StrKey::ValidationSearchUrlTemplate).to_string(),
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

/// Target kind for the self-drawn right-click context menu.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ContextMenuKind {
    /// Terminal text selection right-click menu (`Copy`, `Search`).
    #[default]
    Selection,
    /// Topbar tab right-click menu (`New`, `Rename`, `Move to` -> hover workspace list).
    Tab {
        tab_id: TabId,
        source_workspace_id: WorkspaceId,
    },
}

/// Actions offered by the right-click context menu (terminal selection or topbar tab).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextMenuAction {
    Copy,
    Search,
    TabNew,
    TabRename,
    TabMoveToSubmenu,
    TabMoveToWorkspace(WorkspaceId),
}

/// State of the self-drawn right-click context menu.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuState {
    pub x: f32,
    pub y: f32,
    pub selected_text: String,
    pub hovered_idx: Option<usize>,
    pub kind: ContextMenuKind,
    pub submenu_open: bool,
    pub submenu_hovered_idx: Option<usize>,
    pub submenu_scroll_y: f32,
}

impl ContextMenuState {
    pub fn selection(x: f32, y: f32, selected_text: String) -> Self {
        Self {
            x,
            y,
            selected_text,
            hovered_idx: None,
            kind: ContextMenuKind::Selection,
            submenu_open: false,
            submenu_hovered_idx: None,
            submenu_scroll_y: 0.0,
        }
    }

    pub fn tab(x: f32, y: f32, tab_id: TabId, source_workspace_id: WorkspaceId) -> Self {
        Self {
            x,
            y,
            selected_text: String::new(),
            hovered_idx: None,
            kind: ContextMenuKind::Tab {
                tab_id,
                source_workspace_id,
            },
            submenu_open: false,
            submenu_hovered_idx: None,
            submenu_scroll_y: 0.0,
        }
    }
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

#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuItemLayout {
    pub rect: RectF,
    pub label: String,
    pub trailing_label: Option<String>,
    pub ui_icon: UiIconId,
    pub icon_index: u8,
    pub icon_atlas: IconAtlasKind,
    pub action: ContextMenuAction,
    pub enabled: bool,
    pub hovered: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuLayout {
    pub rect: RectF,
    pub items: Vec<ContextMenuItemLayout>,
    pub submenu_rect: Option<RectF>,
    pub submenu_bridge_rect: Option<RectF>,
    pub submenu_items: Vec<ContextMenuItemLayout>,
    pub submenu_scroll_y: f32,
    pub submenu_content_h: f32,
}

impl ContextMenuLayout {
    pub fn max_submenu_scroll(&self) -> f32 {
        match self.submenu_rect {
            Some(sub) => (self.submenu_content_h - sub.h).max(0.0),
            None => 0.0,
        }
    }

    pub fn hit_test(&self, x: f32, y: f32) -> HitTarget {
        if let Some(sub_rect) = self.submenu_rect
            && sub_rect.contains(x, y)
        {
            for item in &self.submenu_items {
                if item.rect.contains(x, y) {
                    if item.enabled {
                        return HitTarget::ContextMenuItem(item.action.clone());
                    }
                    return HitTarget::ModalSurface;
                }
            }
            return HitTarget::ModalSurface;
        }
        for item in &self.items {
            if item.rect.contains(x, y) {
                if item.enabled {
                    return HitTarget::ContextMenuItem(item.action.clone());
                }
                return HitTarget::ModalSurface;
            }
        }
        if let Some(bridge) = self.submenu_bridge_rect
            && bridge.contains(x, y)
        {
            return HitTarget::ContextMenuItem(ContextMenuAction::TabMoveToSubmenu);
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

const MAX_VISIBLE_TUNNEL_LOG_LINES: usize = 12;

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

fn measure_checkbox_width_scaled(label: &str, max_w: f32, ui_font: &UiFontMetrics) -> f32 {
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

pub fn compute_context_menu_layout(
    menu: &ContextMenuState,
    win_w: f32,
    win_h: f32,
    hovered_target: Option<&HitTarget>,
    lang: Language,
) -> ContextMenuLayout {
    compute_context_menu_layout_with_metrics(menu, win_w, win_h, hovered_target, lang, 7.5, 28.0)
}

pub fn compute_context_menu_layout_with_metrics(
    menu: &ContextMenuState,
    win_w: f32,
    win_h: f32,
    hovered_target: Option<&HitTarget>,
    lang: Language,
    ui_char_advance: f32,
    ui_row_h: f32,
) -> ContextMenuLayout {
    let fallback = UiFontMetrics::fallback(ui_char_advance, 15.5);
    compute_context_menu_layout_with_ui_metrics(
        menu,
        win_w,
        win_h,
        hovered_target,
        lang,
        &fallback,
        ui_row_h,
    )
}

pub fn compute_context_menu_layout_with_ui_metrics(
    menu: &ContextMenuState,
    win_w: f32,
    win_h: f32,
    hovered_target: Option<&HitTarget>,
    lang: Language,
    ui_font: &UiFontMetrics,
    ui_row_h: f32,
) -> ContextMenuLayout {
    compute_context_menu_layout_with_workspaces(
        menu,
        &[],
        win_w,
        win_h,
        hovered_target,
        lang,
        ui_font,
        ui_row_h,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn compute_context_menu_layout_with_workspaces(
    menu: &ContextMenuState,
    workspaces: &[Workspace],
    win_w: f32,
    win_h: f32,
    hovered_target: Option<&HitTarget>,
    lang: Language,
    ui_font: &UiFontMetrics,
    ui_row_h: f32,
) -> ContextMenuLayout {
    let item_h = if ui_row_h.is_finite() {
        ui_row_h.max(28.0)
    } else {
        28.0
    };
    let pad = 6.0_f32;
    let gap = 4.0_f32;

    match &menu.kind {
        ContextMenuKind::Selection => {
            let copy_label = t(lang, StrKey::CommonCopy);
            let search_label = t(lang, StrKey::CommonSearch);
            let max_lbl_w = ui_font
                .measure_text(copy_label, false, 0.9)
                .max(ui_font.measure_text(search_label, false, 0.9));
            let desired_w = (max_lbl_w + 56.0).max(176.0);
            let w = desired_w.min((win_w - 16.0).max(120.0));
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
                    label: copy_label.to_string(),
                    trailing_label: None,
                    ui_icon: UiIconId::Copy,
                    icon_index: UiIconId::Copy.index(),
                    icon_atlas: IconAtlasKind::Ui,
                    action: ContextMenuAction::Copy,
                    enabled: true,
                    hovered: menu.hovered_idx == Some(0)
                        || hovered_target
                            == Some(&HitTarget::ContextMenuItem(ContextMenuAction::Copy)),
                },
                ContextMenuItemLayout {
                    rect: search_rect,
                    label: search_label.to_string(),
                    trailing_label: None,
                    ui_icon: UiIconId::Search,
                    icon_index: UiIconId::Search.index(),
                    icon_atlas: IconAtlasKind::Ui,
                    action: ContextMenuAction::Search,
                    enabled: true,
                    hovered: menu.hovered_idx == Some(1)
                        || hovered_target
                            == Some(&HitTarget::ContextMenuItem(ContextMenuAction::Search)),
                },
            ];

            ContextMenuLayout {
                rect: RectF::new(x, y, w, h),
                items,
                submenu_rect: None,
                submenu_bridge_rect: None,
                submenu_items: Vec::new(),
                submenu_scroll_y: 0.0,
                submenu_content_h: 0.0,
            }
        }
        ContextMenuKind::Tab {
            source_workspace_id,
            ..
        } => {
            let new_label = t(lang, StrKey::TabMenuNew);
            let rename_label = t(lang, StrKey::TabMenuRename);
            let move_label = t(lang, StrKey::TabMenuMoveTo);
            let max_lbl_w = ui_font
                .measure_text(new_label, false, 0.9)
                .max(ui_font.measure_text(rename_label, false, 0.9))
                .max(ui_font.measure_text(move_label, false, 0.9) + 16.0);
            let desired_w = (max_lbl_w + 56.0).max(168.0);
            let w = desired_w.min((win_w - 16.0).max(120.0));
            let h = pad * 2.0 + item_h * 3.0 + gap * 2.0;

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
            let new_rect = RectF::new(x + pad, y + pad, inner_w, item_h);
            let rename_rect = RectF::new(x + pad, y + pad + item_h + gap, inner_w, item_h);
            let move_rect = RectF::new(x + pad, y + pad + (item_h + gap) * 2.0, inner_w, item_h);

            let items = vec![
                ContextMenuItemLayout {
                    rect: new_rect,
                    label: new_label.to_string(),
                    trailing_label: None,
                    ui_icon: UiIconId::Plus,
                    icon_index: UiIconId::Plus.index(),
                    icon_atlas: IconAtlasKind::Ui,
                    action: ContextMenuAction::TabNew,
                    enabled: true,
                    hovered: menu.hovered_idx == Some(0)
                        || hovered_target
                            == Some(&HitTarget::ContextMenuItem(ContextMenuAction::TabNew)),
                },
                ContextMenuItemLayout {
                    rect: rename_rect,
                    label: rename_label.to_string(),
                    trailing_label: None,
                    ui_icon: UiIconId::Rename,
                    icon_index: UiIconId::Rename.index(),
                    icon_atlas: IconAtlasKind::Ui,
                    action: ContextMenuAction::TabRename,
                    enabled: true,
                    hovered: menu.hovered_idx == Some(1)
                        || hovered_target
                            == Some(&HitTarget::ContextMenuItem(ContextMenuAction::TabRename)),
                },
                ContextMenuItemLayout {
                    rect: move_rect,
                    label: move_label.to_string(),
                    trailing_label: Some("›".to_string()),
                    ui_icon: UiIconId::ExternalLink,
                    icon_index: UiIconId::ExternalLink.index(),
                    icon_atlas: IconAtlasKind::Ui,
                    action: ContextMenuAction::TabMoveToSubmenu,
                    enabled: true,
                    hovered: menu.submenu_open
                        || menu.hovered_idx == Some(2)
                        || hovered_target
                            == Some(&HitTarget::ContextMenuItem(
                                ContextMenuAction::TabMoveToSubmenu,
                            )),
                },
            ];

            let main_rect = RectF::new(x, y, w, h);
            if !menu.submenu_open || workspaces.is_empty() {
                return ContextMenuLayout {
                    rect: main_rect,
                    items,
                    submenu_rect: None,
                    submenu_bridge_rect: None,
                    submenu_items: Vec::new(),
                    submenu_scroll_y: 0.0,
                    submenu_content_h: 0.0,
                };
            }

            let mut max_ws_w = 0.0_f32;
            for ws in workspaces {
                let label = ws
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .unwrap_or(dorat_core::workspace::DEFAULT_WORKSPACE_NAME);
                max_ws_w = max_ws_w.max(ui_font.measure_text(label, false, 0.9));
            }
            let sub_w = (max_ws_w + 68.0)
                .clamp(168.0, 280.0)
                .min((win_w - 16.0).max(120.0));
            let count = workspaces.len();
            let sub_content_h = pad * 2.0
                + item_h * (count as f32)
                + gap * (count.saturating_sub(1) as f32);
            let max_sub_h = (win_h - 16.0).max(item_h + pad * 2.0);
            let sub_h = sub_content_h.min(max_sub_h);

            let bridge_gap = 4.0_f32;
            let right_x = main_rect.right() + bridge_gap;
            let (sub_x, bridge_x) = if right_x + sub_w + 8.0 <= win_w {
                (right_x, main_rect.right())
            } else {
                let lx = (main_rect.x - sub_w - bridge_gap).max(8.0);
                (lx, (main_rect.x - bridge_gap).max(0.0))
            };
            let desired_sub_y = move_rect.y - pad;
            let sub_y = desired_sub_y.clamp(8.0, (win_h - sub_h - 8.0).max(8.0));
            let sub_rect = RectF::new(sub_x, sub_y, sub_w, sub_h);
            let bridge_top = main_rect.y.min(sub_rect.y);
            let bridge_bottom = main_rect.bottom().max(sub_rect.bottom());
            let bridge_rect = RectF::new(
                bridge_x,
                bridge_top,
                bridge_gap,
                (bridge_bottom - bridge_top).max(item_h),
            );

            let max_scroll = (sub_content_h - sub_h).max(0.0);
            let scroll_y = if menu.submenu_scroll_y.is_finite() {
                menu.submenu_scroll_y.clamp(0.0, max_scroll)
            } else {
                0.0
            };
            let sub_inner_w = (sub_w - pad * 2.0).max(0.0);

            let mut submenu_items = Vec::with_capacity(count);
            for (idx, ws) in workspaces.iter().enumerate() {
                let label = ws
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .unwrap_or(dorat_core::workspace::DEFAULT_WORKSPACE_NAME)
                    .to_string();
                let is_current = ws.id == *source_workspace_id;
                let enabled = !is_current;
                let action = ContextMenuAction::TabMoveToWorkspace(ws.id.clone());
                let row_y = sub_y + pad + (idx as f32) * (item_h + gap) - scroll_y;
                let row_rect = RectF::new(sub_x + pad, row_y, sub_inner_w, item_h);
                let hovered = enabled
                    && (menu.submenu_hovered_idx == Some(idx)
                        || hovered_target == Some(&HitTarget::ContextMenuItem(action.clone())));
                submenu_items.push(ContextMenuItemLayout {
                    rect: row_rect,
                    label,
                    trailing_label: if is_current {
                        Some("✓".to_string())
                    } else {
                        None
                    },
                    ui_icon: UiIconId::IconGrid,
                    icon_index: dorat_core::icons::workspace_icon_index(&ws.icon),
                    icon_atlas: IconAtlasKind::Workspace,
                    action,
                    enabled,
                    hovered,
                });
            }

            ContextMenuLayout {
                rect: main_rect,
                items,
                submenu_rect: Some(sub_rect),
                submenu_bridge_rect: Some(bridge_rect),
                submenu_items,
                submenu_scroll_y: scroll_y,
                submenu_content_h: sub_content_h,
            }
        }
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
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let modal_scale = ui.scale.clamp(1.0, 1.55);
    let modal_rect = clamp_modal_rect(
        680.0 * modal_scale,
        480.0 * modal_scale,
        input.win_w,
        input.win_h,
    );
    let header_h = ui.header_h.min(modal_rect.h);
    let footer_h = ui.footer_h.min((modal_rect.h - header_h).max(0.0));
    let collapsed = modal_rect.w < 560.0;

    let close_sz = (header_h - 12.0).clamp(22.0, 32.0);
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
        checkbox: None,
    });

    let mut static_buttons = Vec::new();
    let mut static_labels = Vec::new();
    let mut sidebar_rect = None;

    let (vp_x, vp_y, vp_w, vp_h) = if collapsed {
        let tabs_h = ui.row_h.min((modal_rect.h - header_h - footer_h).max(0.0));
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
                    cat.short_label_localized(lang).to_string()
                } else {
                    String::new()
                },
                target: target.clone(),
                enabled: true,
                active: *cat == category,
                hovered: is_modal_hovered(input.hovered_target, &target),
                danger: false,
                ui_icon: Some(cat.icon()),
                checkbox: None,
            });
        }
        (
            modal_rect.x + 8.0,
            modal_rect.y + header_h + tabs_h + 4.0,
            (modal_rect.w - 16.0).max(0.0),
            (modal_rect.h - header_h - tabs_h - footer_h - 8.0).max(0.0),
        )
    } else {
        let max_cat_w = SettingsCategory::ALL
            .iter()
            .map(|c| ui_char_w.measure_text(c.label_localized(lang), false, 0.86))
            .fold(0.0_f32, f32::max);
        let base_sb_w = if modal_rect.w >= 620.0 {
            166.0_f32
        } else {
            156.0_f32
        };
        let sb_w = (max_cat_w + 46.0)
            .max(base_sb_w)
            .min(modal_rect.w * 0.36);
        let sb_h = (modal_rect.h - header_h - footer_h).max(0.0);
        sidebar_rect = Some(RectF::new(modal_rect.x, modal_rect.y + header_h, sb_w, sb_h));
        let mut sy = modal_rect.y + header_h + 10.0;
        let sb_row_h = ui.row_h;
        for cat in SettingsCategory::ALL {
            let target = ModalAction::SelectSettingsCategory(cat);
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(modal_rect.x + 8.0, sy, (sb_w - 16.0).max(0.0), sb_row_h),
                label: cat.label_localized(lang).to_string(),
                target: target.clone(),
                enabled: true,
                active: cat == category,
                hovered: is_modal_hovered(input.hovered_target, &target),
                danger: false,
                ui_icon: Some(cat.icon()),
                checkbox: None,
            });
            sy += sb_row_h + 4.0;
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
    let row_h = ui.btn_h;
    let field_h = ui.field_h;
    let card_header_h = ui.card_header_h;
    let label_h = ui.label_row_h;
    let sub_label_h = ui.sub_label_h;
    let small_line_h = (ui.cell_h * 0.80 + 4.0).round().max(16.0);
    let gap = 6.0_f32;

    match category {
        SettingsCategory::Appearance => {
            // Card 0: Language (Auto (System) + all 9 languages in native autonyms)
            let lang_card_y = cy;
            cy += card_header_h;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsLanguageHint).to_string(),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.82,
            });
            cy += sub_label_h;
            let lang_btn_h = (ui.btn_h - 2.0).max(24.0);
            let auto_act = ModalAction::SetLanguage(LanguagePreference::Auto);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w, lang_btn_h),
                label: t(lang, StrKey::SettingsLanguageAuto).to_string(),
                target: auto_act.clone(),
                enabled: true,
                active: input.config.language == LanguagePreference::Auto,
                hovered: is_modal_hovered(input.hovered_target, &auto_act),
                danger: false,
                ui_icon: Some(UiIconId::Globe),
                checkbox: None,
            });
            cy += lang_btn_h + gap;

            let lang_cols: usize = if inner_w >= (280.0 * ui.scale.max(1.0)).min(480.0) {
                3
            } else {
                2
            };
            let lang_btn_w =
                ((inner_w - gap * (lang_cols as f32 - 1.0)) / lang_cols as f32).max(0.0);
            for (idx, option_lang) in Language::ALL.iter().enumerate() {
                let col_i = idx % lang_cols;
                let row_i = idx / lang_cols;
                let bx = pad + (col_i as f32) * (lang_btn_w + gap);
                let by = cy + (row_i as f32) * (lang_btn_h + gap);
                let pref = LanguagePreference::Fixed(*option_lang);
                let act = ModalAction::SetLanguage(pref);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(bx, by, lang_btn_w, lang_btn_h),
                    label: option_lang.native_name().to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.language == pref,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            let lang_rows = Language::ALL.len().div_ceil(lang_cols);
            cy += (lang_rows as f32) * lang_btn_h
                + (lang_rows.saturating_sub(1) as f32) * gap
                + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, lang_card_y, content_w, cy - lang_card_y),
                title: Some(t(lang, StrKey::SettingsLanguageCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 1: Theme
            let card_y = cy;
            cy += card_header_h;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: tf(
                    lang,
                    StrKey::SettingsActiveTheme,
                    &[
                        ("name", input.resolved_theme_name),
                        ("spec", &input.config.theme),
                    ],
                ),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.85,
            });
            cy += label_h;
            let theme_btn = ModalAction::OpenThemeBrowser;
            let browse_themes_lbl = t(lang, StrKey::SettingsBrowseThemes);
            let browse_themes_w =
                measure_button_width_scaled(browse_themes_lbl, true, 160.0, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, browse_themes_w, row_h),
                label: browse_themes_lbl.to_string(),
                target: theme_btn.clone(),
                enabled: true,
                active: true,
                hovered: is_modal_hovered(input.hovered_target, &theme_btn),
                danger: false,
                ui_icon: Some(UiIconId::Theme),
                checkbox: None,
            });
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some(t(lang, StrKey::SettingsThemeCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 2: Font & Opacity
            let card2_y = cy;
            cy += card_header_h;
            let size_str = format!("{:.0}", input.config.font_size);
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: tf(
                    lang,
                    StrKey::SettingsFontSummary,
                    &[("family", &input.config.font_family), ("size", &size_str)],
                ),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.85,
            });
            cy += label_h;
            let font_btn = ModalAction::OpenFontBrowser;
            let browse_fonts_lbl = t(lang, StrKey::SettingsBrowseFonts);
            let browse_fonts_w =
                measure_button_width_scaled(browse_fonts_lbl, true, 160.0, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, browse_fonts_w, row_h),
                label: browse_fonts_lbl.to_string(),
                target: font_btn.clone(),
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &font_btn),
                danger: false,
                ui_icon: Some(UiIconId::Font),
                checkbox: None,
            });
            cy += row_h + gap;

            // Terminal font size stepper
            let step_w = (34.0 * ui.scale.max(1.0)).clamp(34.0, (inner_w * 0.25).max(34.0));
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
                checkbox: None,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + gap, cy, mid_w, row_h),
                label: tf(lang, StrKey::SettingsFontSizeReset, &[("size", &size_str)]),
                target: ModalAction::FontSizeReset,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontSizeReset),
                danger: false,
                ui_icon: None,
                checkbox: None,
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
                checkbox: None,
            });
            cy += row_h + gap + 4.0;

            // Independent UI Font & UI Font Size (10..=32pt)
            let ui_size_str = format!("{:.0}", input.config.ui_font_size);
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: tf(
                    lang,
                    StrKey::SettingsUiFontSummary,
                    &[
                        ("family", &input.config.ui_font_family),
                        ("size", &ui_size_str),
                    ],
                ),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.85,
            });
            cy += label_h;
            let ui_font_btn = ModalAction::OpenUiFontBrowser;
            let browse_ui_fonts_lbl = t(lang, StrKey::SettingsBrowseUiFonts);
            let browse_ui_fonts_w =
                measure_button_width_scaled(browse_ui_fonts_lbl, true, 160.0, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, browse_ui_fonts_w, row_h),
                label: browse_ui_fonts_lbl.to_string(),
                target: ui_font_btn.clone(),
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ui_font_btn),
                danger: false,
                ui_icon: Some(UiIconId::Font),
                checkbox: None,
            });
            cy += row_h + gap;

            // UI font size stepper [A-] [UI Size: {size}pt (Reset)] [A+]
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, step_w, row_h),
                label: "A-".to_string(),
                target: ModalAction::UiFontSizeDecrease,
                enabled: input.config.ui_font_size > MIN_UI_FONT_SIZE,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::UiFontSizeDecrease),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + gap, cy, mid_w, row_h),
                label: tf(
                    lang,
                    StrKey::SettingsUiFontSizeReset,
                    &[("size", &ui_size_str)],
                ),
                target: ModalAction::UiFontSizeReset,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::UiFontSizeReset),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + mid_w + gap * 2.0, cy, step_w, row_h),
                label: "A+".to_string(),
                target: ModalAction::UiFontSizeIncrease,
                enabled: input.config.ui_font_size < MAX_UI_FONT_SIZE,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::UiFontSizeIncrease),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            cy += row_h + gap + 4.0;

            // Opacity stepper
            let opacity_pct = ((input.config.opacity * 100.0).round() as u32).to_string();
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, step_w, row_h),
                label: "-".to_string(),
                target: ModalAction::OpacityDecrease,
                enabled: input.config.opacity > MIN_OPACITY + 0.001,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::OpacityDecrease),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            scroll_labels.push(ModalLabelVisual {
                x: pad + step_w + gap + 6.0,
                y: cy + ((row_h - ui.cell_h * 0.9) * 0.5).max(2.0),
                max_w: (mid_w - 12.0).max(0.0),
                text: tf(lang, StrKey::ChromeOpacityLabel, &[("pct", &opacity_pct)]),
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
                checkbox: None,
            });
            cy += row_h + gap;

            // Minimum contrast label + 3 equal-width preset buttons (1.0 / 1.1 / 3.0)
            let min_contrast_str = format!("{:.1}", input.config.minimum_contrast);
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy + 2.0,
                max_w: inner_w,
                text: tf(
                    lang,
                    StrKey::SettingsMinimumContrastLabel,
                    &[("value", &min_contrast_str)],
                ),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.85,
            });
            cy += label_h;

            let mc_btn_w = ((inner_w - gap * 2.0) / 3.0).max(0.0);
            for (idx, preset) in MinimumContrastPreset::ALL.iter().copied().enumerate() {
                let target = ModalAction::SetMinimumContrast(preset);
                let bx = pad + (idx as f32) * (mc_btn_w + gap);
                let is_active = (input.config.minimum_contrast - preset.value()).abs() < 0.01;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(bx, cy, mc_btn_w, row_h),
                    label: preset.label().to_string(),
                    target: target.clone(),
                    enabled: true,
                    active: is_active,
                    hovered: is_modal_hovered(input.hovered_target, &target),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card2_y, content_w, cy - card2_y),
                title: Some(t(lang, StrKey::SettingsFontWindowCardTitle).to_string()),
            });
        }
        SettingsCategory::Terminal => {
            // Card 1: Shell & Buffer (with Confirm Before Closing Tab at bottom)
            let card_y = cy;
            cy += card_header_h;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                t(lang, StrKey::SettingsDefaultShellLabel),
                SettingsFieldId::Shell,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 6.0;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                t(lang, StrKey::SettingsScrollbackMbLabel),
                SettingsFieldId::ScrollbackMb,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 8.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsConfirmCloseTabLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            let close_modes = [
                (
                    ConfirmCloseTabMode::Never,
                    t(lang, StrKey::SettingsConfirmCloseNever),
                ),
                (
                    ConfirmCloseTabMode::RunningProcess,
                    t(lang, StrKey::SettingsConfirmCloseRunning),
                ),
                (
                    ConfirmCloseTabMode::Always,
                    t(lang, StrKey::SettingsConfirmCloseAlways),
                ),
            ];
            let seg3_w = ((inner_w - gap * 2.0) / 3.0).max(0.0);
            for (i, (mode, label)) in close_modes.iter().enumerate() {
                let act = ModalAction::SetConfirmCloseTabMode(*mode);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg3_w + gap), cy, seg3_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.confirm_close_tab == *mode,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some(t(lang, StrKey::SettingsShellBufferCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 2: Cursor (style 4-way + blink 3-way)
            let cursor_card_y = cy;
            cy += card_header_h;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsCursorStyleLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            let cursor_styles = [
                (
                    CursorStyleConfig::Block,
                    t(lang, StrKey::SettingsCursorStyleBlock),
                ),
                (
                    CursorStyleConfig::Bar,
                    t(lang, StrKey::SettingsCursorStyleBar),
                ),
                (
                    CursorStyleConfig::Underline,
                    t(lang, StrKey::SettingsCursorStyleUnderline),
                ),
                (
                    CursorStyleConfig::Hollow,
                    t(lang, StrKey::SettingsCursorStyleHollow),
                ),
            ];
            let seg4_w = ((inner_w - gap * 3.0) / 4.0).max(0.0);
            for (i, (style, label)) in cursor_styles.iter().enumerate() {
                let act = ModalAction::SetCursorStyle(*style);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg4_w + gap), cy, seg4_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.cursor_style == *style,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + 8.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsCursorBlinkLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            let blink_modes = [
                (
                    CursorBlinkMode::Off,
                    t(lang, StrKey::SettingsCursorBlinkOff),
                ),
                (
                    CursorBlinkMode::Blink,
                    t(lang, StrKey::SettingsCursorBlinkClassic),
                ),
                (
                    CursorBlinkMode::Breathing,
                    t(lang, StrKey::SettingsCursorBlinkBreathing),
                ),
            ];
            for (i, (mode, label)) in blink_modes.iter().enumerate() {
                let act = ModalAction::SetCursorBlink(*mode);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg3_w + gap), cy, seg3_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.cursor_blink == *mode,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, cursor_card_y, content_w, cy - cursor_card_y),
                title: Some(t(lang, StrKey::SettingsCursorCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 3: Scrolling & Power
            let perf_card_y = cy;
            cy += card_header_h;
            let smooth_lbl = t(lang, StrKey::SettingsSmoothScrollLabel);
            let smooth_w = measure_checkbox_width_scaled(smooth_lbl, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, smooth_w, row_h),
                label: smooth_lbl.to_string(),
                target: ModalAction::ToggleSmoothScroll,
                enabled: true,
                active: input.config.smooth_scroll,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::ToggleSmoothScroll),
                danger: false,
                ui_icon: None,
                checkbox: Some(input.config.smooth_scroll),
            });
            cy += row_h + 8.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsPowerSavingLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            let power_modes = [
                (
                    PowerSavingMode::Auto,
                    t(lang, StrKey::SettingsPowerSavingAuto),
                ),
                (
                    PowerSavingMode::Off,
                    t(lang, StrKey::SettingsPowerSavingOff),
                ),
                (
                    PowerSavingMode::Always,
                    t(lang, StrKey::SettingsPowerSavingAlways),
                ),
            ];
            for (i, (mode, label)) in power_modes.iter().enumerate() {
                let act = ModalAction::SetPowerSavingMode(*mode);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg3_w + gap), cy, seg3_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.power_saving_mode == *mode,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + 6.0;
            let tier_str = match input.power_tier {
                PowerTier::Full => t(lang, StrKey::PowerTierFull),
                PowerTier::Reduced => t(lang, StrKey::PowerTierReduced),
                PowerTier::Saver => t(lang, StrKey::PowerTierSaver),
            };
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: tf(lang, StrKey::SettingsPowerTierActive, &[("tier", tier_str)]),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.82,
            });
            cy += label_h + pad - 4.0;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, perf_card_y, content_w, cy - perf_card_y),
                title: Some(t(lang, StrKey::SettingsPerformanceCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 4: Notifications (Agent policy + Task policy + Include prompt summary)
            let notify_card_y = cy;
            cy += card_header_h;
            let policy_opts = [
                (
                    NotificationPolicy::Off,
                    t(lang, StrKey::SettingsNotifyPolicyOff),
                ),
                (
                    NotificationPolicy::BlockedOnly,
                    t(lang, StrKey::SettingsNotifyPolicyBlockedOnly),
                ),
                (
                    NotificationPolicy::BlockedAndDone,
                    t(lang, StrKey::SettingsNotifyPolicyBlockedAndDone),
                ),
            ];
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsNotifyAgentPolicyLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            for (i, (pol, label)) in policy_opts.iter().enumerate() {
                let act = ModalAction::SetAgentNotificationPolicy(*pol);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg3_w + gap), cy, seg3_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.notifications.agent_policy == *pol,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + 8.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsNotifyTaskPolicyLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            for (i, (pol, label)) in policy_opts.iter().enumerate() {
                let act = ModalAction::SetTaskNotificationPolicy(*pol);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg3_w + gap), cy, seg3_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.notifications.task_policy == *pol,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + 6.0;
            let summary_lbl = t(lang, StrKey::SettingsNotifyIncludePromptSummary);
            let summary_w = measure_checkbox_width_scaled(summary_lbl, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, summary_w, row_h),
                label: summary_lbl.to_string(),
                target: ModalAction::ToggleIncludePromptSummary,
                enabled: true,
                active: input.config.notifications.include_prompt_summary,
                hovered: is_modal_hovered(
                    input.hovered_target,
                    &ModalAction::ToggleIncludePromptSummary,
                ),
                danger: false,
                ui_icon: None,
                checkbox: Some(input.config.notifications.include_prompt_summary),
            });
            cy += row_h + 4.0;
            for line in wrap_modal_text_with_advance(
                t(lang, StrKey::SettingsNotifyPolicyHint),
                inner_w,
                0.80,
                ui_char_w,
            ) {
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: line,
                    bold: false,
                    muted: true,
                    danger: false,
                    scale: 0.80,
                });
                cy += small_line_h;
            }
            cy += pad - 2.0;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, notify_card_y, content_w, cy - notify_card_y),
                title: Some(t(lang, StrKey::SettingsNotificationsCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 5: Task Detection (master toggle + 5 task family toggles when enabled)
            let task_card_y = cy;
            cy += card_header_h;
            let task_en_lbl = t(lang, StrKey::SettingsTaskDetectionEnabled);
            let task_en_w = measure_checkbox_width_scaled(task_en_lbl, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, task_en_w, row_h),
                label: task_en_lbl.to_string(),
                target: ModalAction::ToggleTaskDetectionEnabled,
                enabled: true,
                active: input.config.tasks.enabled,
                hovered: is_modal_hovered(
                    input.hovered_target,
                    &ModalAction::ToggleTaskDetectionEnabled,
                ),
                danger: false,
                ui_icon: None,
                checkbox: Some(input.config.tasks.enabled),
            });
            cy += row_h + 6.0;
            if input.config.tasks.enabled {
                let families = [
                    (TaskFamily::Prompts, t(lang, StrKey::SettingsTaskFamilyPrompts)),
                    (TaskFamily::Tests, t(lang, StrKey::SettingsTaskFamilyTests)),
                    (TaskFamily::Builds, t(lang, StrKey::SettingsTaskFamilyBuilds)),
                    (TaskFamily::Infra, t(lang, StrKey::SettingsTaskFamilyInfra)),
                    (
                        TaskFamily::Transfers,
                        t(lang, StrKey::SettingsTaskFamilyTransfers),
                    ),
                ];
                let col_w = ((inner_w - gap) * 0.5).max(0.0);
                for (i, (fam, label)) in families.iter().enumerate() {
                    let col = i % 2;
                    let row = i / 2;
                    let fx = pad + (col as f32) * (col_w + gap);
                    let fy = cy + (row as f32) * (row_h + 4.0);
                    let enabled = input.config.tasks.is_family_enabled(*fam);
                    let act = ModalAction::ToggleTaskFamily(*fam);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(fx, fy, col_w, row_h),
                        label: (*label).to_string(),
                        target: act.clone(),
                        enabled: true,
                        active: enabled,
                        hovered: is_modal_hovered(input.hovered_target, &act),
                        danger: false,
                        ui_icon: None,
                        checkbox: Some(enabled),
                    });
                }
                let grid_rows = families.len().div_ceil(2) as f32;
                cy += grid_rows * (row_h + 4.0) + 2.0;
            }
            for line in wrap_modal_text_with_advance(
                t(lang, StrKey::SettingsTaskDetectionHint),
                inner_w,
                0.80,
                ui_char_w,
            ) {
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: line,
                    bold: false,
                    muted: true,
                    danger: false,
                    scale: 0.80,
                });
                cy += small_line_h;
            }
            cy += pad - 2.0;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, task_card_y, content_w, cy - task_card_y),
                title: Some(t(lang, StrKey::SettingsTaskDetectionCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 6: Server & Config (local server only)
            if !input.is_remote {
                let sys_card_y = cy;
                cy += card_header_h;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, inner_w, row_h),
                    label: t(lang, StrKey::ChromeOpenConfigToml).to_string(),
                    target: ModalAction::OpenConfigFile,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::OpenConfigFile),
                    danger: false,
                    ui_icon: Some(UiIconId::ExternalLink),
                    checkbox: None,
                });
                cy += row_h + gap;
                if confirm_stop_server {
                    let half_w = ((inner_w - gap) * 0.5).max(0.0);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, half_w, row_h),
                        label: t(lang, StrKey::ChromeConfirmStopAll).to_string(),
                        target: ModalAction::ConfirmStopServer,
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::ConfirmStopServer,
                        ),
                        danger: true,
                        ui_icon: None,
                        checkbox: None,
                    });
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad + half_w + gap, cy, half_w, row_h),
                        label: t(lang, StrKey::CommonCancel).to_string(),
                        target: ModalAction::CancelStopServer,
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::CancelStopServer,
                        ),
                        danger: false,
                        ui_icon: None,
                        checkbox: None,
                    });
                } else {
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, inner_w, row_h),
                        label: t(lang, StrKey::ChromeStopBackgroundServerQuit).to_string(),
                        target: ModalAction::RequestStopServer,
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::RequestStopServer,
                        ),
                        danger: true,
                        ui_icon: None,
                        checkbox: None,
                    });
                }
                cy += row_h + pad;
                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, sys_card_y, content_w, cy - sys_card_y),
                    title: Some(t(lang, StrKey::SettingsServerConfigCardTitle).to_string()),
                });
            }
        }
        SettingsCategory::History => {
            let card_y = cy;
            cy += card_header_h;
            let toggle = ModalAction::ToggleHistoryEnabled;
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w, row_h),
                label: if input.config.history.enabled {
                    t(lang, StrKey::SettingsHistoryPersistenceOn).to_string()
                } else {
                    t(lang, StrKey::SettingsHistoryPersistenceOff).to_string()
                },
                target: toggle.clone(),
                enabled: true,
                active: input.config.history.enabled,
                hovered: is_modal_hovered(input.hovered_target, &toggle),
                danger: false,
                ui_icon: Some(UiIconId::History),
                checkbox: None,
            });
            cy += row_h + gap;
            let encrypt_toggle = ModalAction::ToggleHistoryEncryptScrollback;
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w, row_h),
                label: if input.config.history.encrypt_scrollback {
                    t(lang, StrKey::SettingsHistoryEncryptOn).to_string()
                } else {
                    t(lang, StrKey::SettingsHistoryEncryptOff).to_string()
                },
                target: encrypt_toggle.clone(),
                enabled: true,
                active: input.config.history.encrypt_scrollback,
                hovered: is_modal_hovered(input.hovered_target, &encrypt_toggle),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            cy += row_h + 4.0;
            for line in wrap_modal_text_with_advance(
                t(lang, StrKey::SettingsHistoryEncryptHint),
                inner_w,
                0.80,
                ui_char_w,
            ) {
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: line,
                    bold: false,
                    muted: true,
                    danger: false,
                    scale: 0.80,
                });
                cy += small_line_h;
            }
            if input.history_encryption_paused {
                cy += 2.0;
                for line in wrap_modal_text_with_advance(
                    t(lang, StrKey::SettingsHistoryEncryptPausedWarning),
                    inner_w,
                    0.82,
                    ui_char_w,
                ) {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: inner_w,
                        text: line,
                        bold: true,
                        muted: false,
                        danger: true,
                        scale: 0.82,
                    });
                    cy += small_line_h;
                }
            }
            cy += 4.0;
            let max_screen = MAX_HISTORY_SCREEN_MAX_LINES.to_string();
            let screen_lbl = tf(
                lang,
                StrKey::SettingsHistoryScreenMaxLinesLabel,
                &[("max", &max_screen)],
            );
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                &screen_lbl,
                SettingsFieldId::HistoryScreenMaxLines,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 4.0;
            let max_shell = MAX_HISTORY_SHELL_MAX_ENTRIES.to_string();
            let shell_lbl = tf(
                lang,
                StrKey::SettingsHistoryShellMaxEntriesLabel,
                &[("max", &max_shell)],
            );
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                &shell_lbl,
                SettingsFieldId::HistoryShellMaxEntries,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 6.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: tf(
                    lang,
                    StrKey::SettingsHistoryDirectory,
                    &[("dir", input.history_dir_display)],
                ),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.82,
            });
            cy += label_h;

            if confirm_clear_history {
                let half_w = ((inner_w - gap) * 0.5).max(0.0);
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: t(lang, StrKey::SettingsHistoryConfirmClearPrompt).to_string(),
                    bold: false,
                    muted: false,
                    danger: true,
                    scale: 0.84,
                });
                cy += sub_label_h;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, half_w, row_h),
                    label: t(lang, StrKey::SettingsHistoryConfirmClear).to_string(),
                    target: ModalAction::ConfirmClearHistoryCache,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::ConfirmClearHistoryCache,
                    ),
                    danger: true,
                    ui_icon: Some(UiIconId::Trash),
                    checkbox: None,
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + half_w + gap, cy, half_w, row_h),
                    label: t(lang, StrKey::CommonCancel).to_string(),
                    target: ModalAction::CancelClearHistoryCache,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::CancelClearHistoryCache,
                    ),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            } else {
                let clear_lbl = t(lang, StrKey::SettingsHistoryClearCache);
                let clear_w =
                    measure_button_width_scaled(clear_lbl, true, 180.0, inner_w, ui_char_w);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, clear_w, row_h),
                    label: clear_lbl.to_string(),
                    target: ModalAction::RequestClearHistoryCache,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::RequestClearHistoryCache,
                    ),
                    danger: true,
                    ui_icon: Some(UiIconId::Trash),
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some(t(lang, StrKey::SettingsHistoryCardTitle).to_string()),
            });
        }
        SettingsCategory::Keybindings => {
            if let Some((target_act, conflict_act, binding)) = pending_conflict {
                let warn_y = cy;
                cy += 8.0;
                let shortcut_disp = binding.format_display(input.is_macos);
                let conflict_name = t(lang, conflict_act.str_key());
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: tf(
                        lang,
                        StrKey::SettingsKeybindingConflict,
                        &[("shortcut", &shortcut_disp), ("action", conflict_name)],
                    ),
                    bold: true,
                    muted: false,
                    danger: true,
                    scale: 0.85,
                });
                cy += sub_label_h;
                let half_w = ((inner_w - gap) * 0.5).max(0.0);
                let target_name = t(lang, target_act.str_key());
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, half_w, row_h),
                    label: tf(
                        lang,
                        StrKey::SettingsKeybindingReplaceFor,
                        &[("action", target_name)],
                    ),
                    target: ModalAction::ConfirmConflictReplace,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::ConfirmConflictReplace,
                    ),
                    danger: true,
                    ui_icon: None,
                    checkbox: None,
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + half_w + gap, cy, half_w, row_h),
                    label: t(lang, StrKey::CommonCancel).to_string(),
                    target: ModalAction::CancelConflict,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CancelConflict),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
                cy += row_h + 8.0;
                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, warn_y, content_w, cy - warn_y),
                    title: None,
                });
                cy += 8.0;
            }

            let card_y = cy;
            cy += card_header_h;
            let reset_lbl = t(lang, StrKey::CommonReset);
            let reset_btn_w = measure_button_width_scaled(
                reset_lbl,
                false,
                50.0,
                (inner_w * 0.28).max(50.0),
                ui_char_w,
            );
            let bind_btn_w = (112.0 * ui.scale.max(1.0)).min(inner_w * 0.42);
            let label_w = (inner_w - bind_btn_w - reset_btn_w - gap * 2.0).max(40.0);

            for action in KeyActionId::ALL {
                let is_rec = recording_action == Some(action);
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy + ((row_h - ui.cell_h * 0.85) * 0.5).max(2.0),
                    max_w: label_w,
                    text: t(lang, action.str_key()).to_string(),
                    bold: is_rec,
                    muted: false,
                    danger: false,
                    scale: 0.85,
                });
                let bind_label = if is_rec {
                    t(lang, StrKey::SettingsKeybindingPressKeys).to_string()
                } else {
                    input
                        .config
                        .keybindings
                        .get(action)
                        .map(|b| b.format_display(input.is_macos))
                        .unwrap_or_else(|| t(lang, StrKey::SettingsKeybindingUnbound).to_string())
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
                    checkbox: None,
                });
                let rst_target = ModalAction::ResetKeybinding(action);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + label_w + bind_btn_w + gap * 2.0, cy, reset_btn_w, row_h),
                    label: reset_lbl.to_string(),
                    target: rst_target.clone(),
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &rst_target),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
                cy += row_h + 4.0;
            }
            cy += 4.0;
            let reset_all_lbl = t(lang, StrKey::SettingsKeybindingResetAll);
            let reset_all_w =
                measure_button_width_scaled(reset_all_lbl, true, 180.0, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, reset_all_w, row_h),
                label: reset_all_lbl.to_string(),
                target: ModalAction::ResetAllKeybindings,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::ResetAllKeybindings),
                danger: true,
                ui_icon: Some(UiIconId::Keyboard),
                checkbox: None,
            });
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some(t(lang, StrKey::SettingsKeybindingsCardTitle).to_string()),
            });
        }
        SettingsCategory::Remote => {
            // Edge-to-edge full-width Login / Logout button at the very top of Settings -> Remote.
            let top_btn_h = (ui.row_h + 4.0).max(32.0);
            if input.is_remote {
                let logout_act = ModalAction::LogoutFromRemoteHost;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(0.0, cy, content_w, top_btn_h),
                    label: t(lang, StrKey::SettingsRemoteLogoutButton).to_string(),
                    target: logout_act.clone(),
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &logout_act),
                    danger: true,
                    ui_icon: Some(UiIconId::Globe),
                    checkbox: None,
                });
            } else {
                let login_act = ModalAction::OpenRemoteLoginFromSettings;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(0.0, cy, content_w, top_btn_h),
                    label: t(lang, StrKey::SettingsRemoteLoginButton).to_string(),
                    target: login_act.clone(),
                    enabled: true,
                    active: true,
                    hovered: is_modal_hovered(input.hovered_target, &login_act),
                    danger: false,
                    ui_icon: Some(UiIconId::Globe),
                    checkbox: None,
                });
            }
            cy += top_btn_h + 12.0;

            if input.is_remote {
                let card_y = cy;
                cy += card_header_h;
                let host = input
                    .remote_host_label
                    .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer));
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: tf(lang, StrKey::SettingsRemoteConnectedTo, &[("host", host)]),
                    bold: true,
                    muted: false,
                    danger: false,
                    scale: 0.88,
                });
                cy += (label_h + 2.0).max(22.0);
                let fit_lbl = t(lang, StrKey::ChromeFitRemotePty);
                let fit_w =
                    measure_button_width_scaled(fit_lbl, true, 160.0, inner_w, ui_char_w);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, fit_w, row_h),
                    label: fit_lbl.to_string(),
                    target: ModalAction::FitRemotePty,
                    enabled: true,
                    active: true,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::FitRemotePty),
                    danger: false,
                    ui_icon: Some(UiIconId::Globe),
                    checkbox: None,
                });
                cy += row_h + 8.0;

                // Local Echo Prediction (Mosh) toggle
                let echo_act = ModalAction::ToggleRemoteLocalEcho;
                let echo_lbl = if input.config.remote.local_echo {
                    t(lang, StrKey::SettingsRemoteLocalEchoOn)
                } else {
                    t(lang, StrKey::SettingsRemoteLocalEchoOff)
                };
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, inner_w, row_h),
                    label: echo_lbl.to_string(),
                    target: echo_act.clone(),
                    enabled: true,
                    active: input.config.remote.local_echo,
                    hovered: is_modal_hovered(input.hovered_target, &echo_act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
                cy += row_h + 4.0;
                for line in wrap_modal_text_with_advance(
                    t(lang, StrKey::SettingsRemoteLocalEchoHint),
                    inner_w,
                    0.80,
                    ui_char_w,
                ) {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: inner_w,
                        text: line,
                        bold: false,
                        muted: true,
                        danger: false,
                        scale: 0.80,
                    });
                    cy += small_line_h;
                }
                cy += pad - 2.0;
                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                    title: Some(t(lang, StrKey::SettingsRemoteServerCardTitle).to_string()),
                });
            } else {
                // Card 1: Remote Access — Local 127.0.0.1 listen, Cloudflare URL, Password,
                // single Remote Access toggle, Progress, and Local Echo toggle.
                let card_y = cy;
                cy += card_header_h;

                // 1. Local Listen Address (strictly 127.0.0.1 only) + editable Port
                let count_str = input.connected_clients.to_string();
                let port_str = input.config.remote.port.to_string();
                let local_str = if let Some(addr) = input.remote_listening {
                    tf(
                        lang,
                        StrKey::SettingsRemoteLocalListenClients,
                        &[("addr", addr), ("count", &count_str)],
                    )
                } else if input.config.remote.enabled {
                    tf(
                        lang,
                        StrKey::SettingsRemoteLocalListenStarting,
                        &[("port", &port_str)],
                    )
                } else {
                    tf(
                        lang,
                        StrKey::SettingsRemoteLocalListenOff,
                        &[("port", &port_str)],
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
                cy += sub_label_h;

                cy = push_labeled_field(
                    &mut scroll_labels,
                    &mut scroll_fields,
                    pad,
                    cy,
                    inner_w,
                    t(lang, StrKey::SettingsRemoteLocalPortLabel),
                    SettingsFieldId::RemotePort,
                    fields,
                    input.hovered_target,
                    false,
                    lang,
                    ui,
                    ui_char_w,
                );
                cy += 6.0;

                // 2. Remote Cloudflare Listen Address + Copy URL
                let (public_text, public_muted) = match input.remote_tunnel {
                    RemoteTunnelState::Connected {
                        provider,
                        public_url,
                        edge_colo,
                        rtt_ms,
                    } => {
                        let mut line = tf(
                            lang,
                            StrKey::SettingsRemoteCloudflareUrl,
                            &[
                                (
                                    "provider",
                                    provider
                                        .unwrap_or(TunnelProvider::Cloudflare)
                                        .display_name(),
                                ),
                                ("url", public_url),
                            ],
                        );
                        if let Some(colo) = edge_colo.as_deref().filter(|c| !c.is_empty()) {
                            line.push_str(&format!(" ({colo})"));
                        }
                        if let Some(rtt) = rtt_ms {
                            line.push_str(&format!(" \u{00B7} {rtt} ms"));
                        }
                        (line, false)
                    }
                    RemoteTunnelState::Reconnecting {
                        provider,
                        public_url: Some(url),
                        ..
                    } => (
                        tf(
                            lang,
                            StrKey::SettingsRemoteCloudflareUrl,
                            &[
                                (
                                    "provider",
                                    provider
                                        .unwrap_or(TunnelProvider::Cloudflare)
                                        .display_name(),
                                ),
                                ("url", url),
                            ],
                        ),
                        true,
                    ),
                    RemoteTunnelState::Connecting { detail, .. } if !detail.trim().is_empty() => (
                        tf(
                            lang,
                            StrKey::SettingsRemoteCloudflareDetail,
                            &[("detail", detail)],
                        ),
                        true,
                    ),
                    RemoteTunnelState::Connecting { .. } => (
                        t(lang, StrKey::SettingsRemoteCloudflareConnecting).to_string(),
                        true,
                    ),
                    RemoteTunnelState::Disabled
                    | RemoteTunnelState::Reconnecting {
                        public_url: None, ..
                    }
                    | RemoteTunnelState::Error { .. } => (
                        t(lang, StrKey::SettingsRemoteCloudflareNone).to_string(),
                        true,
                    ),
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
                cy += sub_label_h;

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
                    label: t(lang, StrKey::SettingsRemoteCopyUrl).to_string(),
                    target: ModalAction::CopyPublicUrl,
                    enabled: has_public_url,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyPublicUrl),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                    checkbox: None,
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + copy_btn_w + gap, cy, copy_btn_w, row_h),
                    label: t(lang, StrKey::SettingsRemoteCopyToken).to_string(),
                    target: ModalAction::CopyRemoteToken,
                    enabled: has_active_password,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyRemoteToken),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                    checkbox: None,
                });
                cy += row_h + gap;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, inner_w, row_h),
                    label: t(lang, StrKey::SettingsRemoteCopyFixedUrl).to_string(),
                    target: ModalAction::CopyFixedUrl,
                    enabled: has_active_password,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyFixedUrl),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                    checkbox: None,
                });
                cy += row_h + 8.0;

                // 3. Current Password (Show/Hide + Regenerate)
                let min_pw_str = MIN_REMOTE_PASSWORD_LEN.to_string();
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: tf(
                        lang,
                        StrKey::SettingsRemotePasswordLabel,
                        &[("min", &min_pw_str)],
                    ),
                    bold: false,
                    muted: false,
                    danger: false,
                    scale: 0.84,
                });
                cy += sub_label_h;

                let pw_field_state = fields.remote_password.clone();
                let regen_lbl = t(lang, StrKey::SettingsRemoteRegenerate);
                let rev_lbl = if pw_field_state.reveal_password {
                    t(lang, StrKey::CommonHide)
                } else {
                    t(lang, StrKey::CommonShow)
                };
                let regen_w = measure_button_width_scaled(
                    regen_lbl,
                    false,
                    84.0,
                    (inner_w * 0.34).max(84.0),
                    ui_char_w,
                );
                let rev_w = measure_button_width_scaled(
                    rev_lbl,
                    false,
                    50.0,
                    (inner_w * 0.22).max(50.0),
                    ui_char_w,
                );
                let pw_field_w = (inner_w - rev_w - regen_w - 12.0).max(0.0);
                let rev_act = ModalAction::TogglePasswordReveal;
                let reveal_button = Some(ModalButtonVisual {
                    rect: RectF::new(pad + pw_field_w + 6.0, cy, rev_w, field_h),
                    label: rev_lbl.to_string(),
                    target: rev_act.clone(),
                    enabled: true,
                    active: pw_field_state.reveal_password,
                    hovered: is_modal_hovered(input.hovered_target, &rev_act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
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
                    label: regen_lbl.to_string(),
                    target: ModalAction::RegenerateRemotePassword,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::RegenerateRemotePassword,
                    ),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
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
                    cy += small_line_h;
                }
                cy += 6.0;

                // 4. Single Remote Access Toggle (starts/stops BOTH local 127.0.0.1 and Cloudflare)
                let toggle = ModalAction::ToggleRemoteEnabled;
                let toggle_lbl = if input.config.remote.enabled {
                    t(lang, StrKey::SettingsRemoteAccessOn)
                } else {
                    t(lang, StrKey::SettingsRemoteAccessOff)
                };
                let show_retry = matches!(
                    input.remote_tunnel,
                    RemoteTunnelState::Reconnecting { .. } | RemoteTunnelState::Error { .. }
                );
                if show_retry {
                    let retry_lbl = t(lang, StrKey::CommonRetry);
                    let retry_w = measure_button_width_scaled(
                        retry_lbl,
                        false,
                        72.0,
                        (inner_w * 0.32).max(72.0),
                        ui_char_w,
                    );
                    let toggle_w = (inner_w - retry_w - gap).max(0.0);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, toggle_w, row_h),
                        label: toggle_lbl.to_string(),
                        target: toggle.clone(),
                        enabled: true,
                        active: input.config.remote.enabled,
                        hovered: is_modal_hovered(input.hovered_target, &toggle),
                        danger: false,
                        ui_icon: Some(UiIconId::Globe),
                        checkbox: None,
                    });
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad + toggle_w + gap, cy, retry_w, row_h),
                        label: retry_lbl.to_string(),
                        target: ModalAction::RetryRemoteTunnel,
                        enabled: true,
                        active: true,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::RetryRemoteTunnel,
                        ),
                        danger: matches!(input.remote_tunnel, RemoteTunnelState::Error { .. }),
                        ui_icon: None,
                        checkbox: None,
                    });
                } else {
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, inner_w, row_h),
                        label: toggle_lbl.to_string(),
                        target: toggle.clone(),
                        enabled: true,
                        active: input.config.remote.enabled,
                        hovered: is_modal_hovered(input.hovered_target, &toggle),
                        danger: false,
                        ui_icon: Some(UiIconId::Globe),
                        checkbox: None,
                    });
                }
                cy += row_h + 8.0;

                // 5. Status + Progress Bar directly underneath the Remote Access button
                let (status_text, status_bold, status_muted, status_danger) =
                    match input.remote_tunnel {
                        RemoteTunnelState::Disabled => {
                            if input.config.remote.enabled {
                                (
                                    t(lang, StrKey::SettingsRemoteStatusStarting).to_string(),
                                    true,
                                    false,
                                    false,
                                )
                            } else {
                                (
                                    t(lang, StrKey::SettingsRemoteStatusOff).to_string(),
                                    false,
                                    true,
                                    false,
                                )
                            }
                        }
                        RemoteTunnelState::Connecting {
                            stage,
                            progress_pct,
                            ..
                        } => {
                            let pct_str = progress_pct.to_string();
                            (
                                tf(
                                    lang,
                                    StrKey::SettingsRemoteStatusStage,
                                    &[
                                        ("stage", tunnel_stage_label(*stage, lang)),
                                        ("pct", &pct_str),
                                    ],
                                ),
                                true,
                                false,
                                false,
                            )
                        }
                        RemoteTunnelState::Connected {
                            edge_colo, rtt_ms, ..
                        } => {
                            let mut s = match edge_colo.as_deref().filter(|c| !c.is_empty()) {
                                Some(colo) => tf(
                                    lang,
                                    StrKey::SettingsRemoteStatusConnectedColo,
                                    &[("colo", colo)],
                                ),
                                None => t(lang, StrKey::SettingsRemoteStatusConnected).to_string(),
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
                        } => {
                            let attempt_str = attempt.to_string();
                            let pct_str = progress_pct.to_string();
                            (
                                tf(
                                    lang,
                                    StrKey::SettingsRemoteStatusReconnecting,
                                    &[
                                        ("attempt", &attempt_str),
                                        ("stage", tunnel_stage_label(*stage, lang)),
                                        ("pct", &pct_str),
                                    ],
                                ),
                                true,
                                false,
                                false,
                            )
                        }
                        RemoteTunnelState::Error { .. } => (
                            t(lang, StrKey::SettingsRemoteStatusError).to_string(),
                            true,
                            false,
                            true,
                        ),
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
                cy += sub_label_h;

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
                            text: tf(
                                lang,
                                StrKey::CommonErrorWithDetail,
                                &[("detail", last_error)],
                            ),
                            bold: false,
                            muted: false,
                            danger: true,
                            scale: 0.82,
                        });
                        cy += sub_label_h;
                    }
                    RemoteTunnelState::Error {
                        message,
                        retry_in_secs,
                    } => {
                        scroll_labels.push(ModalLabelVisual {
                            x: pad,
                            y: cy,
                            max_w: inner_w,
                            text: tf(lang, StrKey::CommonErrorWithDetail, &[("detail", message)]),
                            bold: false,
                            muted: false,
                            danger: true,
                            scale: 0.82,
                        });
                        cy += sub_label_h;
                        if let Some(secs) = retry_in_secs {
                            let secs_str = secs.to_string();
                            scroll_labels.push(ModalLabelVisual {
                                x: pad,
                                y: cy,
                                max_w: inner_w,
                                text: tf(
                                    lang,
                                    StrKey::SettingsRemoteNextAutoRetry,
                                    &[("secs", &secs_str)],
                                ),
                                bold: false,
                                muted: false,
                                danger: true,
                                scale: 0.80,
                            });
                            cy += small_line_h;
                        }
                    }
                    _ => {}
                }

                // 6. Local Echo Prediction (Mosh) toggle
                cy += 4.0;
                let echo_act = ModalAction::ToggleRemoteLocalEcho;
                let echo_lbl = if input.config.remote.local_echo {
                    t(lang, StrKey::SettingsRemoteLocalEchoOn)
                } else {
                    t(lang, StrKey::SettingsRemoteLocalEchoOff)
                };
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, inner_w, row_h),
                    label: echo_lbl.to_string(),
                    target: echo_act.clone(),
                    enabled: true,
                    active: input.config.remote.local_echo,
                    hovered: is_modal_hovered(input.hovered_target, &echo_act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
                cy += row_h + 4.0;
                for line in wrap_modal_text_with_advance(
                    t(lang, StrKey::SettingsRemoteLocalEchoHint),
                    inner_w,
                    0.80,
                    ui_char_w,
                ) {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: inner_w,
                        text: line,
                        bold: false,
                        muted: true,
                        danger: false,
                        scale: 0.80,
                    });
                    cy += small_line_h;
                }

                cy += pad - 2.0;
                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                    title: Some(t(lang, StrKey::SettingsRemoteAccessCardTitle).to_string()),
                });
                cy += 10.0;

                // Card 2: Tunnel Log (UTC) directly below Remote Access card
                let log_card_y = cy;
                let copy_log_lbl = t(lang, StrKey::SettingsRemoteCopyLog);
                let copy_log_w = measure_button_width_scaled(
                    copy_log_lbl,
                    true,
                    82.0,
                    (inner_w * 0.45).max(82.0).min(inner_w),
                    ui_char_w,
                );
                let copy_log_h = (ui.btn_h - 6.0).max(20.0);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(
                        pad + (inner_w - copy_log_w).max(0.0),
                        log_card_y + 4.0,
                        copy_log_w,
                        copy_log_h,
                    ),
                    label: copy_log_lbl.to_string(),
                    target: ModalAction::CopyTunnelLog,
                    enabled: !input.remote_tunnel_logs.is_empty(),
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyTunnelLog),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                    checkbox: None,
                });
                cy += (copy_log_h + 8.0).max(card_header_h + 4.0);

                if input.remote_tunnel_logs.is_empty() {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: inner_w,
                        text: t(lang, StrKey::SettingsRemoteNoTunnelEvents).to_string(),
                        bold: false,
                        muted: true,
                        danger: false,
                        scale: 0.80,
                    });
                    cy += sub_label_h;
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
                        cy += small_line_h;
                    }
                }
                cy += pad - 2.0;

                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, log_card_y, content_w, cy - log_card_y),
                    title: Some(t(lang, StrKey::SettingsRemoteTunnelLogTitle).to_string()),
                });
            }
        }
        SettingsCategory::Ssh => {
            // Card 1: Add / Edit SSH Host form
            let form_card_y = cy;
            cy += card_header_h;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                t(lang, StrKey::SettingsSshTitleLabel),
                SettingsFieldId::SshHostTitle,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 6.0;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                t(lang, StrKey::SettingsSshCommandLabel),
                SettingsFieldId::SshHostCommand,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 8.0;
            let is_editing = fields.editing_ssh_index.is_some();
            let submit_lbl = if is_editing {
                t(lang, StrKey::SettingsSshSaveButton)
            } else {
                t(lang, StrKey::SettingsSshAddButton)
            };
            let submit_w =
                measure_button_width_scaled(submit_lbl, false, 96.0, inner_w * 0.5, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, submit_w, row_h),
                label: submit_lbl.to_string(),
                target: ModalAction::SaveSshHost,
                enabled: true,
                active: true,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::SaveSshHost),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            if is_editing {
                let cancel_lbl = t(lang, StrKey::SettingsSshCancelButton);
                let cancel_w = measure_button_width_scaled(
                    cancel_lbl,
                    false,
                    80.0,
                    (inner_w - submit_w - gap).max(0.0),
                    ui_char_w,
                );
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + submit_w + gap, cy, cancel_w, row_h),
                    label: cancel_lbl.to_string(),
                    target: ModalAction::CancelEditSshHost,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::CancelEditSshHost,
                    ),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, form_card_y, content_w, cy - form_card_y),
                title: Some(
                    if is_editing {
                        t(lang, StrKey::SettingsSshEditCardTitle)
                    } else {
                        t(lang, StrKey::SettingsSshAddCardTitle)
                    }
                    .to_string(),
                ),
            });
            cy += 10.0;

            // Card 2: Configured SSH Hosts list
            let list_card_y = cy;
            cy += card_header_h;
            if input.config.ssh_hosts.is_empty() {
                for line in wrap_modal_text_with_advance(
                    t(lang, StrKey::SettingsSshEmptyListHint),
                    inner_w,
                    0.82,
                    ui_char_w,
                ) {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: inner_w,
                        text: line,
                        bold: false,
                        muted: true,
                        danger: false,
                        scale: 0.82,
                    });
                    cy += small_line_h;
                }
                cy += pad - 2.0;
            } else {
                let icon_btn_w = (row_h * 1.05).clamp(26.0, 44.0);
                let text_w = (inner_w - icon_btn_w * 2.0 - gap * 2.0).max(40.0);
                let item_h = (label_h + small_line_h).max(row_h + 4.0);
                for (idx, host) in input.config.ssh_hosts.iter().enumerate() {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: text_w,
                        text: host.title.clone(),
                        bold: true,
                        muted: false,
                        danger: false,
                        scale: 0.88,
                    });
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy + label_h - 2.0,
                        max_w: text_w,
                        text: host.command.clone(),
                        bold: false,
                        muted: true,
                        danger: false,
                        scale: 0.78,
                    });
                    let btn_y = cy + ((item_h - row_h) * 0.5).max(0.0);
                    let edit_act = ModalAction::EditSshHost(idx);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad + text_w + gap, btn_y, icon_btn_w, row_h),
                        label: String::new(),
                        target: edit_act.clone(),
                        enabled: true,
                        active: fields.editing_ssh_index == Some(idx),
                        hovered: is_modal_hovered(input.hovered_target, &edit_act),
                        danger: false,
                        ui_icon: Some(UiIconId::Rename),
                        checkbox: None,
                    });
                    let del_act = ModalAction::DeleteSshHost(idx);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(
                            pad + text_w + icon_btn_w + gap * 2.0,
                            btn_y,
                            icon_btn_w,
                            row_h,
                        ),
                        label: String::new(),
                        target: del_act.clone(),
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(input.hovered_target, &del_act),
                        danger: true,
                        ui_icon: Some(UiIconId::Trash),
                        checkbox: None,
                    });
                    cy += item_h + gap;
                }
                cy += pad - gap;
            }
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, list_card_y, content_w, cy - list_card_y),
                title: Some(t(lang, StrKey::SettingsSshListCardTitle).to_string()),
            });
        }
        SettingsCategory::Content => {
            let card_y = cy;
            cy += card_header_h;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                t(lang, StrKey::SettingsContentSearchUrlLabel),
                SettingsFieldId::ContentSearchUrlTemplate,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 4.0;
            let presets = [
                ("Google", "https://www.google.com/search?q={query}"),
                ("Bing", "https://www.bing.com/search?q={query}"),
                ("DuckDuckGo", "https://duckduckgo.com/?q={query}"),
                ("GitHub", "https://github.com/search?q={query}"),
            ];
            let preset_h = (ui.btn_h - 4.0).max(22.0);
            let pw = ((inner_w - gap * 3.0) / 4.0).max(0.0);
            for (i, (name, tpl)) in presets.iter().enumerate() {
                let act = ModalAction::SetSearchTemplatePreset((*tpl).to_string());
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (pw + gap), cy, pw, preset_h),
                    label: (*name).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: fields.content_search_url_template.text.trim() == *tpl,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += preset_h + 8.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsContentUrlClickBehavior).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            let modes = [
                (
                    UrlClickMode::Smart,
                    t(lang, StrKey::SettingsContentUrlClickSmart),
                ),
                (
                    UrlClickMode::Direct,
                    t(lang, StrKey::SettingsContentUrlClickDirect),
                ),
                (
                    UrlClickMode::Modifier,
                    t(lang, StrKey::SettingsContentUrlClickModifier),
                ),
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
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some(t(lang, StrKey::SettingsContentCardTitle).to_string()),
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
    let btn_h = ui.btn_h.min((footer_h - 6.0).max(0.0));
    let btn_y = foot_y + (footer_h - btn_h) * 0.5;
    let save_lbl = t(lang, StrKey::CommonApplySave);
    let close_lbl = t(lang, StrKey::CommonClose);
    let save_w = measure_button_width_scaled(save_lbl, false, 96.0, modal_rect.w * 0.45, ui_char_w);
    let close_w =
        measure_button_width_scaled(close_lbl, false, 72.0, modal_rect.w * 0.32, ui_char_w);

    if let Some(fb) = save_feedback.or(input.status_message) {
        let danger = is_feedback_danger(fb, lang);
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + 12.0,
            y: btn_y + ((btn_h - ui.cell_h * 0.82) * 0.5).max(2.0),
            max_w: (modal_rect.w - save_w - close_w - 36.0).max(0.0),
            text: fb.to_string(),
            bold: false,
            muted: !danger,
            danger,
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
        label: close_lbl.to_string(),
        target: ModalAction::Close,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::Close),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - save_w - 10.0, btn_y, save_w, btn_h),
        label: save_lbl.to_string(),
        target: ModalAction::SaveSettings,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::SaveSettings),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: if input.is_remote {
            t(lang, StrKey::ChromeSettingsRemote).to_string()
        } else {
            t(lang, StrKey::ChromeSettings).to_string()
        },
        close_button,
        sidebar_rect,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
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
    lang: Language,
    ui: UiMetrics,
    ui_char_w: &UiFontMetrics,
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
    y += ui.sub_label_h;

    let field_state = fields.get(id).clone();
    let rev_lbl = if field_state.reveal_password {
        t(lang, StrKey::CommonHide)
    } else {
        t(lang, StrKey::CommonShow)
    };
    let rev_w = if has_reveal {
        measure_button_width_scaled(rev_lbl, false, 54.0, (w * 0.3).max(54.0), ui_char_w)
    } else {
        0.0
    };
    let field_w = if has_reveal {
        (w - rev_w - 6.0).max(0.0)
    } else {
        w
    };
    let field_h = ui.field_h;
    let reveal_button = has_reveal.then(|| {
        let act = ModalAction::TogglePasswordReveal;
        ModalButtonVisual {
            rect: RectF::new(x + field_w + 6.0, y, rev_w, field_h),
            label: rev_lbl.to_string(),
            target: act.clone(),
            enabled: true,
            active: field_state.reveal_password,
            hovered: is_modal_hovered(hovered_target, &act),
            danger: false,
            ui_icon: None,
            checkbox: None,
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
        y += (ui.cell_h * 0.8 + 4.0).round().max(16.0);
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
    show_more: bool,
    raw_scroll_y: f32,
    preview_theme: &str,
    swatches: &[ThemeSwatchPreview],
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let modal_scale = ui.scale.clamp(1.0, 1.55);
    let modal_rect = clamp_modal_rect(
        640.0 * modal_scale,
        480.0 * modal_scale,
        input.win_w,
        input.win_h,
    );
    let header_h = ui.header_h.min(modal_rect.h);
    let footer_h = ui.footer_h.min((modal_rect.h - header_h).max(0.0));
    let pad = 10.0_f32;
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = (header_h - 12.0).clamp(22.0, 32.0);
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
        checkbox: None,
    });

    let mut static_fields = Vec::new();
    let mut static_buttons = Vec::new();
    let mut y = modal_rect.y + header_h + 4.0;

    // Search field
    let search_h = (ui.field_h - 2.0).max(24.0);
    static_fields.push(ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, y, inner_w, search_h),
        field: search.clone(),
        focused: search_focused,
        target: ModalAction::ThemeBrowserFocusSearch,
        reveal_button: None,
    });
    y += search_h + 6.0;

    // Filter bar: [All] [Dark] [Light] spanning full `inner_w` cleanly.
    let bar_h = (ui.btn_h - 4.0).max(22.0);
    let gap = 4.0_f32;
    let filters = [
        (ThemeFilter::All, t(lang, StrKey::ModalThemesFilterAll)),
        (ThemeFilter::Dark, t(lang, StrKey::ModalThemesFilterDark)),
        (ThemeFilter::Light, t(lang, StrKey::ModalThemesFilterLight)),
    ];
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
            checkbox: None,
        });
    }
    y += bar_h + 6.0;

    let foot_y = modal_rect.bottom() - footer_h;
    let vp_h = (foot_y - y - 4.0).max(0.0);
    let scroll_viewport = RectF::new(modal_rect.x + pad, y, inner_w, vp_h);

    let query = search.text.trim().to_ascii_lowercase();
    let is_swatch_selected = |name: &str| -> bool {
        preview_theme == name || preview_theme.contains(&format!(":{name}"))
    };
    let mut filtered: Vec<&ThemeSwatchPreview> = Vec::new();
    let mut hidden_more_count: usize = 0;
    for s in swatches {
        let mode_ok = match filter {
            ThemeFilter::All => true,
            ThemeFilter::Dark => s.is_dark,
            ThemeFilter::Light => !s.is_dark,
        };
        let query_ok = query.is_empty() || s.name.to_ascii_lowercase().contains(&query);
        if !(mode_ok && query_ok) {
            continue;
        }
        if show_more || s.is_curated || is_swatch_selected(&s.name) {
            filtered.push(s);
        } else {
            hidden_more_count += 1;
        }
    }

    let list_w = (scroll_viewport.w - 10.0).max(0.0);
    let cols: usize = if list_w >= 400.0 { 2 } else { 1 };
    let card_gap = 6.0_f32;
    let card_w = ((list_w - card_gap * (cols as f32 - 1.0)) / cols as f32).max(0.0);
    let card_h = (ui.cell_h * 0.86 + 34.0).round().max(54.0);

    let rows_count = filtered.len().div_ceil(cols);
    let content_h = if rows_count == 0 {
        ui.row_h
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
        let selected = is_swatch_selected(&sw.name);
        scroll_swatches.push(ModalSwatchCardVisual {
            rect: RectF::new(sx, sy, card_w, card_h),
            swatch: (*sw).clone(),
            selected,
            hovered: is_modal_hovered(input.hovered_target, &act),
            target: act,
        });
    }

    // Footer buttons
    let btn_h = ui.btn_h.min((footer_h - 6.0).max(0.0));
    let btn_y = foot_y + (footer_h - btn_h) * 0.5;
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let apply_lbl = t(lang, StrKey::CommonApply);
    let max_each = (modal_rect.w * 0.34).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 78.0, max_each, ui_char_w);
    let apply_w = measure_button_width_scaled(apply_lbl, false, 78.0, max_each, ui_char_w);
    let cancel_x = modal_rect.right() - apply_w - cancel_w - 16.0;

    if hidden_more_count > 0 {
        let count_str = hidden_more_count.to_string();
        let more_lbl = tf(lang, StrKey::ModalThemesMore, &[("count", &count_str)]);
        let avail_left = (cancel_x - (modal_rect.x + pad) - 8.0).max(0.0);
        if avail_left >= 56.0 {
            let more_w = measure_button_width_scaled(&more_lbl, false, 96.0, avail_left, ui_char_w);
            let act = ModalAction::ThemeBrowserShowMore;
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad, btn_y, more_w, btn_h),
                label: more_lbl,
                target: act.clone(),
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &act),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
        }
    }

    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(cancel_x, btn_y, cancel_w, btn_h),
        label: cancel_lbl.to_string(),
        target: ModalAction::ThemeBrowserCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::ThemeBrowserCancel),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - apply_w - 10.0, btn_y, apply_w, btn_h),
        label: apply_lbl.to_string(),
        target: ModalAction::ThemeBrowserConfirm,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::ThemeBrowserConfirm),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalThemesTitle).to_string(),
        close_button,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_font_browser_modal(
    input: &ModalLayoutInput<'_>,
    target: FontBrowserTarget,
    search: &TextFieldState,
    search_focused: bool,
    raw_scroll_y: f32,
    available_fonts: &[String],
    preview_font: &str,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let modal_scale = ui.scale.clamp(1.0, 1.55);
    let modal_rect = clamp_modal_rect(
        640.0 * modal_scale,
        440.0 * modal_scale,
        input.win_w,
        input.win_h,
    );
    let header_h = ui.header_h.min(modal_rect.h);
    let footer_h = ui.footer_h.min((modal_rect.h - header_h).max(0.0));
    let pad = 10.0_f32;
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = (header_h - 12.0).clamp(22.0, 32.0);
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
        checkbox: None,
    });

    let mut static_fields = Vec::new();
    let mut static_buttons = Vec::new();
    let mut y = modal_rect.y + header_h + 4.0;

    let search_h = (ui.field_h - 2.0).max(24.0);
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
    let mut bundled_fonts: Vec<&String> = Vec::new();
    let mut system_fonts: Vec<&String> = Vec::new();
    for name in available_fonts {
        if !query.is_empty() && !name.to_ascii_lowercase().contains(&query) {
            continue;
        }
        if is_bundled_font_name(name) {
            bundled_fonts.push(name);
        } else {
            system_fonts.push(name);
        }
    }

    let row_h = ui.btn_h;
    let gap = 4.0_f32;
    let section_h = ui.section_h;
    let section_gap = 6.0_f32;
    let mut total_h = 0.0_f32;
    if !bundled_fonts.is_empty() {
        total_h += section_h
            + (bundled_fonts.len() as f32) * row_h
            + (bundled_fonts.len().saturating_sub(1) as f32) * gap;
    }
    if !system_fonts.is_empty() {
        if !bundled_fonts.is_empty() {
            total_h += section_gap;
        }
        total_h += section_h
            + (system_fonts.len() as f32) * row_h
            + (system_fonts.len().saturating_sub(1) as f32) * gap;
    }
    let content_h = if total_h <= 0.0 { ui.row_h } else { total_h };
    let max_scroll = (content_h - scroll_viewport.h).max(0.0);
    let clamped_scroll = if raw_scroll_y.is_finite() {
        raw_scroll_y.clamp(0.0, max_scroll)
    } else {
        0.0
    };

    let row_w = (scroll_viewport.w - 10.0).max(0.0);
    let mut scroll_labels = Vec::new();
    let mut scroll_font_rows = Vec::with_capacity(bundled_fonts.len() + system_fonts.len());
    let mut cursor_y = 0.0_f32;

    if !bundled_fonts.is_empty() {
        scroll_labels.push(ModalLabelVisual {
            x: scroll_viewport.x + 2.0,
            y: scroll_viewport.y + cursor_y + 2.0 - clamped_scroll,
            max_w: row_w,
            text: t(lang, StrKey::ModalFontsSectionBuiltIn).to_string(),
            bold: true,
            muted: true,
            danger: false,
            scale: 0.78,
        });
        cursor_y += section_h;
        for (idx, font_name) in bundled_fonts.iter().enumerate() {
            let ry = scroll_viewport.y + cursor_y - clamped_scroll;
            let act = ModalAction::FontBrowserSelectPreview((*font_name).clone());
            scroll_font_rows.push(ModalFontRowVisual {
                rect: RectF::new(scroll_viewport.x, ry, row_w, row_h),
                font_name: (*font_name).clone(),
                selected: font_name.eq_ignore_ascii_case(preview_font),
                hovered: is_modal_hovered(input.hovered_target, &act),
                target: act,
            });
            cursor_y += row_h;
            if idx + 1 < bundled_fonts.len() {
                cursor_y += gap;
            }
        }
    }

    if !system_fonts.is_empty() {
        if !bundled_fonts.is_empty() {
            cursor_y += section_gap;
        }
        scroll_labels.push(ModalLabelVisual {
            x: scroll_viewport.x + 2.0,
            y: scroll_viewport.y + cursor_y + 2.0 - clamped_scroll,
            max_w: row_w,
            text: t(lang, StrKey::ModalFontsSectionSystem).to_string(),
            bold: true,
            muted: true,
            danger: false,
            scale: 0.78,
        });
        cursor_y += section_h;
        for (idx, font_name) in system_fonts.iter().enumerate() {
            let ry = scroll_viewport.y + cursor_y - clamped_scroll;
            let act = ModalAction::FontBrowserSelectPreview((*font_name).clone());
            scroll_font_rows.push(ModalFontRowVisual {
                rect: RectF::new(scroll_viewport.x, ry, row_w, row_h),
                font_name: (*font_name).clone(),
                selected: font_name.eq_ignore_ascii_case(preview_font),
                hovered: is_modal_hovered(input.hovered_target, &act),
                target: act,
            });
            cursor_y += row_h;
            if idx + 1 < system_fonts.len() {
                cursor_y += gap;
            }
        }
    }

    let btn_h = ui.btn_h.min((footer_h - 6.0).max(0.0));
    let btn_y = foot_y + (footer_h - btn_h) * 0.5;
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let apply_lbl = t(lang, StrKey::CommonApply);
    let max_each = (modal_rect.w * 0.44).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 84.0, max_each, ui_char_w);
    let apply_w = measure_button_width_scaled(apply_lbl, false, 84.0, max_each, ui_char_w);
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - apply_w - cancel_w - 16.0,
            btn_y,
            cancel_w,
            btn_h,
        ),
        label: cancel_lbl.to_string(),
        target: ModalAction::FontBrowserCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontBrowserCancel),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - apply_w - 10.0, btn_y, apply_w, btn_h),
        label: apply_lbl.to_string(),
        target: ModalAction::FontBrowserConfirm,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontBrowserConfirm),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });

    let (title, font_preview_size, font_preview_use_ui_font) = match target {
        FontBrowserTarget::Terminal => (
            t(lang, StrKey::ModalFontsTitle).to_string(),
            input.config.font_size,
            false,
        ),
        FontBrowserTarget::Ui => (
            t(lang, StrKey::ModalUiFontsTitle).to_string(),
            input.config.ui_font_size,
            true,
        ),
    };

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title,
        close_button,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels: Vec::new(),
        static_buttons,
        static_fields,
        scroll_viewport: Some(scroll_viewport),
        scroll_content_h: content_h,
        scroll_y: clamped_scroll,
        scroll_cards: Vec::new(),
        scroll_labels,
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows,
        scroll_icon_tiles: Vec::new(),
        font_preview_rect,
        font_preview_name: Some(preview_font.to_string()),
        font_preview_size,
        font_preview_use_ui_font,
    }
}

fn build_workspace_rename_modal(
    input: &ModalLayoutInput<'_>,
    field: &TextFieldState,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let header_h = ui.header_h;
    let line_h = ui.label_row_h;
    let field_h = ui.row_h;
    let btn_h = ui.row_h;
    let pad = 12.0_f32;
    let desired_w = (400.0 * ui.scale.clamp(1.0, 1.45)).max(400.0);
    let est_modal_w = clamp_modal_rect(desired_w, 200.0, input.win_w, input.win_h).w;
    let est_inner_w = (est_modal_w - pad * 2.0).max(40.0);
    let prompt_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::ModalRenameWorkspacePrompt),
        est_inner_w,
        0.85,
        ui_char_w,
    );
    let prompt_block_h = (prompt_lines.len().max(1) as f32) * line_h;
    let desired_h =
        (header_h + 6.0 + prompt_block_h + 4.0 + field_h + 16.0 + btn_h + 12.0).max(168.0);
    let modal_rect = clamp_modal_rect(desired_w, desired_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let prompt_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::ModalRenameWorkspacePrompt),
        inner_w,
        0.85,
        ui_char_w,
    );

    let prompt_y = modal_rect.y + header_h + 4.0;
    let mut static_labels = Vec::with_capacity(prompt_lines.len());
    for (idx, line) in prompt_lines.iter().enumerate() {
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y: prompt_y + (idx as f32) * line_h,
            max_w: inner_w,
            text: line.clone(),
            bold: false,
            muted: true,
            danger: false,
            scale: 0.85,
        });
    }
    let field_y = prompt_y + (prompt_lines.len().max(1) as f32) * line_h + 4.0;
    let static_fields = vec![ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, field_y, inner_w, field_h),
        field: field.clone(),
        focused: true,
        target: ModalAction::WorkspaceRenameFocusField,
        reveal_button: None,
    }];

    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let save_lbl = t(lang, StrKey::CommonSave);
    let max_each = ((inner_w - 8.0) * 0.5).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 84.0, max_each, ui_char_w);
    let save_w = measure_button_width_scaled(save_lbl, false, 84.0, max_each, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(field_y + field_h + 6.0);
    let static_buttons = vec![
        ModalButtonVisual {
            rect: RectF::new(
                modal_rect.right() - save_w - cancel_w - 20.0,
                btn_y,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::WorkspaceRenameCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceRenameCancel),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - save_w - 12.0, btn_y, save_w, btn_h),
            label: save_lbl.to_string(),
            target: ModalAction::WorkspaceRenameConfirm,
            enabled: true,
            active: true,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceRenameConfirm),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: true,
        modal_rect,
        title: t(lang, StrKey::ModalRenameWorkspaceTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}

fn format_workspace_icon_caption(
    meta: &dorat_core::icons::WorkspaceIconMeta,
    lang: Language,
) -> String {
    // Per Decision 3B: the 64 preset icon names & 8 categories remain untranslated English.
    if meta.id == DEFAULT_WORKSPACE_ICON_ID {
        tf(
            lang,
            StrKey::ModalIconSummaryDefault,
            &[("name", meta.label), ("category", meta.category)],
        )
    } else {
        tf(
            lang,
            StrKey::ModalIconSummary,
            &[("name", meta.label), ("category", meta.category)],
        )
    }
}

fn build_workspace_icon_picker_modal(
    input: &ModalLayoutInput<'_>,
    workspace_id: &str,
    workspace_name: &str,
    current_icon: &str,
    raw_scroll_y: f32,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let modal_scale = ui.scale.clamp(1.0, 1.45);
    let modal_rect = clamp_modal_rect(
        404.0 * modal_scale,
        468.0 * modal_scale,
        input.win_w,
        input.win_h,
    );
    let pad = 12.0_f32;
    let header_h = ui.header_h.min(modal_rect.h);
    let caption_h = (ui.label_row_h + 2.0).max(22.0);
    let footer_h = (ui.footer_h + 2.0).max(40.0).min((modal_rect.h - header_h).max(0.0));
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = (header_h - 12.0).clamp(22.0, 32.0);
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
        checkbox: None,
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
        text: format_workspace_icon_caption(active_meta, lang),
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

    let btn_h = ui.btn_h.min((footer_h - 8.0).max(0.0));
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let btn_w = measure_button_width_scaled(cancel_lbl, false, 88.0, inner_w, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 8.0).max(vp.bottom() + 4.0);
    let static_buttons = vec![ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - btn_w - 12.0, btn_y, btn_w, btn_h),
        label: cancel_lbl.to_string(),
        target: ModalAction::WorkspaceIconPickerCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceIconPickerCancel),
        danger: false,
        ui_icon: None,
        checkbox: None,
    }];

    let unnamed_en = "(Unnamed)";
    let unnamed_loc = t(lang, StrKey::CommonUnnamed);
    let title = if workspace_name.trim().is_empty()
        || workspace_name == unnamed_en
        || workspace_name == unnamed_loc
    {
        t(lang, StrKey::ModalChooseIconTitle).to_string()
    } else {
        tf(
            lang,
            StrKey::ModalChooseIconForWorkspace,
            &[("name", workspace_name)],
        )
    };

    ModalLayout {
        backdrop_dismissible: true,
        modal_rect,
        title,
        close_button,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}

/// Wraps modal prose to fit inside `max_w` logical points using the same glyph advance
/// Wraps modal prose using the active UI font's measured logical advances (`UiFontMetrics`).
fn wrap_modal_text_with_advance(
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

fn build_confirm_delete_workspace_modal(
    input: &ModalLayoutInput<'_>,
    workspace_id: &str,
    workspace_name: &str,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (400.0 * ui.scale.clamp(1.0, 1.45)).max(400.0);
    let pad = 12.0_f32;
    let scale = 0.9_f32;
    let line_h = ui_line_h.max(20.0);
    let btn_h = ui.row_h;
    let header_off = ui.header_h + 10.0;

    let preview_w = clamp_modal_rect(desired_w, 156.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let message = tf(
        lang,
        StrKey::ModalDeleteWorkspacePrompt,
        &[("name", workspace_name)],
    );
    let wrapped = wrap_modal_text_with_advance(&message, preview_inner_w, scale, ui_char_w);
    let needed_h =
        (header_off + (wrapped.len().max(1) as f32) * line_h + 16.0 + btn_h + 12.0).max(156.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let delete_lbl = t(lang, StrKey::CommonDelete);
    let max_each = ((inner_w - 8.0) * 0.5).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 88.0, max_each, ui_char_w);
    let delete_w = measure_button_width_scaled(delete_lbl, true, 96.0, max_each, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + header_off + line_h);

    let mut static_labels = Vec::with_capacity(wrapped.len());
    for (idx, line) in wrapped.into_iter().enumerate() {
        let y = modal_rect.y + header_off + (idx as f32) * line_h;
        if idx > 0 && y + line_h * 0.75 > btn_y - 4.0 {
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
            rect: RectF::new(
                modal_rect.right() - delete_w - cancel_w - 20.0,
                btn_y,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::DeleteWorkspaceCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::DeleteWorkspaceCancel),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - delete_w - 12.0, btn_y, delete_w, btn_h),
            label: delete_lbl.to_string(),
            target: confirm_act.clone(),
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &confirm_act),
            danger: true,
            ui_icon: Some(UiIconId::Trash),
            checkbox: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalDeleteWorkspaceTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}

fn build_confirm_close_tab_modal(
    input: &ModalLayoutInput<'_>,
    tab_id: &str,
    tab_title: &str,
    guard: &CloseTabGuardInfo,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (460.0 * ui.scale.clamp(1.0, 1.45)).max(460.0);
    let pad = 12.0_f32;
    let prompt_scale = 0.9_f32;
    let detail_scale = 0.84_f32;
    let prompt_lh = ui_line_h.max(20.0);
    let detail_lh = ui.sub_label_h.max(18.0);
    let btn_h = ui.row_h;
    let header_off = ui.header_h + 10.0;

    let preview_w = clamp_modal_rect(desired_w, 168.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);

    let prompt = if guard.always_only {
        tf(lang, StrKey::ModalCloseTabPromptAlways, &[("title", tab_title)])
    } else {
        tf(lang, StrKey::ModalCloseTabPromptActive, &[("title", tab_title)])
    };
    let prompt_lines =
        wrap_modal_text_with_advance(&prompt, preview_inner_w, prompt_scale, ui_char_w);

    // Up to 3 structured context rows: Coding Agent (name + status), Program, Directory.
    let mut detail_rows: Vec<(String, bool)> = Vec::new();
    if let Some((agent_name, status)) = &guard.active_agent {
        let status_lbl = match status {
            TabAgentStatus::Working => t(lang, StrKey::ModalCloseTabAgentWorking),
            TabAgentStatus::Blocked => t(lang, StrKey::ModalCloseTabAgentBlocked),
            TabAgentStatus::Idle
            | TabAgentStatus::Done
            | TabAgentStatus::Error
            | TabAgentStatus::None => t(lang, StrKey::ModalCloseTabAgentIdle),
        };
        let row = tf(
            lang,
            StrKey::ModalCloseTabRowAgent,
            &[("agent", agent_name.as_str()), ("status", status_lbl)],
        );
        detail_rows.push((row, true));
    }
    if guard.has_running_command {
        let prog = guard
            .program_name
            .as_deref()
            .unwrap_or_else(|| t(lang, StrKey::ModalCloseTabProgramGeneric));
        let row = tf(lang, StrKey::ModalCloseTabRowProgram, &[("program", prog)]);
        detail_rows.push((row, true));
    }
    if let Some(cwd) = &guard.cwd {
        let row = tf(
            lang,
            StrKey::ModalCloseTabRowDirectory,
            &[("cwd", cwd.as_str())],
        );
        detail_rows.push((row, false));
    }

    let mut wrapped_details: Vec<(String, bool)> = Vec::new();
    for (row, bold) in detail_rows {
        for line in wrap_modal_text_with_advance(&row, preview_inner_w, detail_scale, ui_char_w) {
            wrapped_details.push((line, bold));
        }
    }

    let detail_gap = if wrapped_details.is_empty() { 0.0 } else { 8.0 };
    let needed_h = (header_off
        + (prompt_lines.len().max(1) as f32) * prompt_lh
        + detail_gap
        + (wrapped_details.len() as f32) * detail_lh
        + 16.0
        + btn_h
        + 12.0)
        .max(168.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let confirm_lbl = t(lang, StrKey::ModalCloseTabConfirmBtn);
    let max_each = ((inner_w - 8.0) * 0.5).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 88.0, max_each, ui_char_w);
    let confirm_w = measure_button_width_scaled(confirm_lbl, false, 108.0, max_each, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + header_off + prompt_lh);

    let mut static_labels = Vec::with_capacity(prompt_lines.len() + wrapped_details.len());
    let mut y = modal_rect.y + header_off;
    for (idx, line) in prompt_lines.into_iter().enumerate() {
        if idx > 0 && y + prompt_lh * 0.75 > btn_y - 4.0 {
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
            scale: prompt_scale,
        });
        y += prompt_lh;
    }
    if !wrapped_details.is_empty() {
        y += 6.0;
        for (line, bold) in wrapped_details {
            if y + detail_lh * 0.75 > btn_y - 4.0 {
                break;
            }
            static_labels.push(ModalLabelVisual {
                x: modal_rect.x + pad,
                y,
                max_w: inner_w,
                text: line,
                bold,
                muted: !bold,
                danger: false,
                scale: detail_scale,
            });
            y += detail_lh;
        }
    }

    let confirm_act = ModalAction::CloseTabConfirm(tab_id.to_string());
    let static_buttons = vec![
        ModalButtonVisual {
            rect: RectF::new(
                modal_rect.right() - confirm_w - cancel_w - 20.0,
                btn_y,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::CloseTabCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::CloseTabCancel),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - confirm_w - 12.0, btn_y, confirm_w, btn_h),
            label: confirm_lbl.to_string(),
            target: confirm_act.clone(),
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &confirm_act),
            danger: true,
            ui_icon: None,
            checkbox: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalCloseTabTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}

fn build_confirm_quit_modal(input: &ModalLayoutInput<'_>, remaining_secs: u8) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (480.0 * ui.scale.clamp(1.0, 1.45)).max(480.0);
    let pad = 12.0_f32;
    let gap = 8.0_f32;
    let btn_h = ui.row_h;
    let primary_scale = 0.9_f32;
    let secondary_scale = 0.82_f32;
    let primary_lh = ui_line_h.max(20.0);
    let secondary_lh = ui.sub_label_h.max(18.0);
    let header_off = ui.header_h + 8.0;
    let rem = remaining_secs.max(1);
    let rem_str = rem.to_string();

    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let stop_lbl = t(lang, StrKey::ModalQuitStopServerBtn);
    let keep_label = tf(lang, StrKey::ModalQuitKeepServerBtn, &[("secs", &rem_str)]);

    let preview_w = clamp_modal_rect(desired_w, 176.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let cancel_w_need =
        measure_button_width_scaled(cancel_lbl, false, 72.0, preview_inner_w, ui_char_w);
    let stop_w_need =
        measure_button_width_scaled(stop_lbl, false, 128.0, preview_inner_w, ui_char_w);
    let keep_w_need =
        measure_button_width_scaled(&keep_label, false, 148.0, preview_inner_w, ui_char_w);
    let stacked_buttons = preview_inner_w < 340.0
        || (cancel_w_need + stop_w_need + keep_w_need + gap * 2.0) > preview_inner_w;
    let buttons_block_h = if stacked_buttons {
        btn_h * 2.0 + gap
    } else {
        btn_h
    };
    let primary_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::ModalQuitPrompt),
        preview_inner_w,
        primary_scale,
        ui_char_w,
    );
    let secondary_text = tf(lang, StrKey::ModalQuitCountdown, &[("secs", &rem_str)]);
    let secondary_lines = wrap_modal_text_with_advance(
        &secondary_text,
        preview_inner_w,
        secondary_scale,
        ui_char_w,
    );
    let body_h = (primary_lines.len().max(1) as f32) * primary_lh
        + 4.0
        + (secondary_lines.len().max(1) as f32) * secondary_lh;
    let needed_h = (header_off + body_h + 16.0 + buttons_block_h + 12.0).max(168.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_block_top =
        (modal_rect.bottom() - buttons_block_h - 12.0).max(modal_rect.y + header_off + primary_lh);

    let mut static_labels = Vec::with_capacity(primary_lines.len() + secondary_lines.len());
    let mut y = modal_rect.y + header_off;
    for (idx, line) in primary_lines.into_iter().enumerate() {
        if idx > 0 && y + primary_lh * 0.75 > btn_block_top - 4.0 {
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
        if y + secondary_lh * 0.75 > btn_block_top - 4.0 {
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
                checkbox: None,
            },
            ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad, row2_y, half_w, btn_h),
                label: cancel_lbl.to_string(),
                target: ModalAction::QuitCancel,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitCancel),
                danger: false,
                ui_icon: None,
                checkbox: None,
            },
            ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad + half_w + gap, row2_y, half_w, btn_h),
                label: stop_lbl.to_string(),
                target: ModalAction::QuitAndStopServerConfirm,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(
                    input.hovered_target,
                    &ModalAction::QuitAndStopServerConfirm,
                ),
                danger: true,
                ui_icon: None,
                checkbox: None,
            },
        ]
    } else {
        let cancel_w = cancel_w_need;
        let stop_w = stop_w_need;
        let keep_w = (inner_w - cancel_w - stop_w - gap * 2.0).max(keep_w_need.min(inner_w));
        let x0 = modal_rect.x + pad;
        let x1 = x0 + cancel_w + gap;
        let x2 = x1 + stop_w + gap;
        vec![
            ModalButtonVisual {
                rect: RectF::new(x0, btn_block_top, cancel_w, btn_h),
                label: cancel_lbl.to_string(),
                target: ModalAction::QuitCancel,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitCancel),
                danger: false,
                ui_icon: None,
                checkbox: None,
            },
            ModalButtonVisual {
                rect: RectF::new(x1, btn_block_top, stop_w, btn_h),
                label: stop_lbl.to_string(),
                target: ModalAction::QuitAndStopServerConfirm,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(
                    input.hovered_target,
                    &ModalAction::QuitAndStopServerConfirm,
                ),
                danger: true,
                ui_icon: None,
                checkbox: None,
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
                checkbox: None,
            },
        ]
    };

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalQuitTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}

fn build_confirm_quit_stop_server_modal(input: &ModalLayoutInput<'_>) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (430.0 * ui.scale.clamp(1.0, 1.45)).max(430.0);
    let pad = 12.0_f32;
    let btn_h = ui.row_h;
    let primary_scale = 0.9_f32;
    let secondary_scale = 0.82_f32;
    let primary_lh = ui_line_h.max(20.0);
    let secondary_lh = ui.sub_label_h.max(18.0);
    let header_off = ui.header_h + 8.0;

    let preview_w = clamp_modal_rect(desired_w, 164.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let primary_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::ModalQuitStopPrompt),
        preview_inner_w,
        primary_scale,
        ui_char_w,
    );
    let secondary_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::ModalQuitStopDetail),
        preview_inner_w,
        secondary_scale,
        ui_char_w,
    );
    let body_h = (primary_lines.len().max(1) as f32) * primary_lh
        + 4.0
        + (secondary_lines.len().max(1) as f32) * secondary_lh;
    let needed_h = (header_off + body_h + 16.0 + btn_h + 12.0).max(164.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let confirm_lbl = t(lang, StrKey::ModalQuitStopConfirmBtn);
    let max_each = ((inner_w - 8.0) * 0.5).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 88.0, max_each, ui_char_w);
    let confirm_w = measure_button_width_scaled(confirm_lbl, false, 112.0, max_each, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + header_off + primary_lh);

    let mut static_labels = Vec::with_capacity(primary_lines.len() + secondary_lines.len());
    let mut y = modal_rect.y + header_off;
    for (idx, line) in primary_lines.into_iter().enumerate() {
        if idx > 0 && y + primary_lh * 0.75 > btn_y - 4.0 {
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
        if y + secondary_lh * 0.75 > btn_y - 4.0 {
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
            rect: RectF::new(
                modal_rect.right() - confirm_w - cancel_w - 20.0,
                btn_y,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::QuitStopServerCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitStopServerCancel),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - confirm_w - 12.0, btn_y, confirm_w, btn_h),
            label: confirm_lbl.to_string(),
            target: ModalAction::QuitStopServerConfirm,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitStopServerConfirm),
            danger: true,
            ui_icon: None,
            checkbox: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalQuitStopTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}

fn build_notice_modal(input: &ModalLayoutInput<'_>, title: &str, message: &str) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (400.0 * ui.scale.clamp(1.0, 1.45)).max(400.0);
    let pad = 12.0_f32;
    let scale = 0.88_f32;
    let line_h = ui_line_h.max(20.0);
    let btn_h = ui.row_h;
    let header_off = ui.header_h + 10.0;

    let preview_w = clamp_modal_rect(desired_w, 156.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let wrapped = wrap_modal_text_with_advance(message, preview_inner_w, scale, ui_char_w);
    let needed_h =
        (header_off + (wrapped.len().max(1) as f32) * line_h + 16.0 + btn_h + 12.0).max(156.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let ok_lbl = t(lang, StrKey::CommonOk);
    let btn_w = measure_button_width_scaled(ok_lbl, false, 84.0, inner_w, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + header_off + line_h);

    let mut static_labels = Vec::with_capacity(wrapped.len());
    for (idx, line) in wrapped.into_iter().enumerate() {
        let y = modal_rect.y + header_off + (idx as f32) * line_h;
        if idx > 0 && y + line_h * 0.75 > btn_y - 4.0 {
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
        label: ok_lbl.to_string(),
        target: ModalAction::DismissNotice,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::DismissNotice),
        danger: false,
        ui_icon: None,
        checkbox: None,
    }];

    ModalLayout {
        backdrop_dismissible: true,
        modal_rect,
        title: title.to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}

struct FooterBtnSpec {
    label: String,
    target: ModalAction,
    enabled: bool,
    active: bool,
    danger: bool,
    ui_icon: Option<UiIconId>,
    min_w: f32,
}

fn footer_rows_needed(
    specs: &[FooterBtnSpec],
    inner_w: f32,
    gap: f32,
    ui_char_w: &UiFontMetrics,
) -> usize {
    if specs.is_empty() {
        return 0;
    }
    let total: f32 = specs
        .iter()
        .map(|s| measure_button_width_scaled(&s.label, s.ui_icon.is_some(), s.min_w, inner_w, ui_char_w))
        .sum::<f32>()
        + gap * (specs.len().saturating_sub(1) as f32);
    if total <= inner_w + 0.5 || specs.len() <= 1 {
        1
    } else {
        2
    }
}

#[allow(clippy::too_many_arguments)]
fn layout_footer_buttons(
    specs: Vec<FooterBtnSpec>,
    x0: f32,
    y0: f32,
    inner_w: f32,
    btn_h: f32,
    gap: f32,
    hovered_target: Option<&HitTarget>,
    ui_char_w: &UiFontMetrics,
) -> Vec<ModalButtonVisual> {
    if specs.is_empty() {
        return Vec::new();
    }
    let widths: Vec<f32> = specs
        .iter()
        .map(|s| measure_button_width_scaled(&s.label, s.ui_icon.is_some(), s.min_w, inner_w, ui_char_w))
        .collect();
    let total: f32 = widths.iter().sum::<f32>() + gap * (specs.len().saturating_sub(1) as f32);

    let mut out = Vec::with_capacity(specs.len());
    if total <= inner_w + 0.5 || specs.len() <= 1 {
        let mut x = x0 + (inner_w - total).max(0.0);
        for (spec, w) in specs.into_iter().zip(widths) {
            let hovered = is_modal_hovered(hovered_target, &spec.target);
            out.push(ModalButtonVisual {
                rect: RectF::new(x, y0, w.min(inner_w), btn_h),
                label: spec.label,
                target: spec.target,
                enabled: spec.enabled,
                active: spec.active,
                hovered,
                danger: spec.danger,
                ui_icon: spec.ui_icon,
                checkbox: None,
            });
            x += w + gap;
        }
    } else {
        let split = specs.len().div_ceil(2);
        let (row1, row2) = specs.split_at(split);
        for (row_idx, row_specs) in [row1, row2].into_iter().enumerate() {
            if row_specs.is_empty() {
                continue;
            }
            let ry = y0 + (row_idx as f32) * (btn_h + gap);
            let count = row_specs.len() as f32;
            let each_w = ((inner_w - gap * (count - 1.0)) / count).max(0.0);
            for (col_idx, spec) in row_specs.iter().enumerate() {
                let bx = x0 + (col_idx as f32) * (each_w + gap);
                let hovered = is_modal_hovered(hovered_target, &spec.target);
                out.push(ModalButtonVisual {
                    rect: RectF::new(bx, ry, each_w, btn_h),
                    label: spec.label.clone(),
                    target: spec.target.clone(),
                    enabled: spec.enabled,
                    active: spec.active,
                    hovered,
                    danger: spec.danger,
                    ui_icon: spec.ui_icon,
                    checkbox: None,
                });
            }
        }
    }
    out
}

fn build_remote_connecting_modal(
    input: &ModalLayoutInput<'_>,
    host_display: &str,
    stage: RemoteConnectStage,
    progress_pct: u8,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let desired_w = (456.0 * ui.scale.clamp(1.0, 1.45)).max(456.0);
    let pad = 14.0_f32;
    let gap = 8.0_f32;
    let btn_h = ui.row_h;
    let detail_scale = 0.86_f32;
    let detail_lh = ui.sub_label_h.max(18.0);
    let header_off = ui.header_h + 6.0;
    let host_lh = (ui.label_row_h + 2.0).max(22.0);
    let progress_lh = ui.label_row_h.max(20.0);

    let stage_detail = match stage {
        RemoteConnectStage::Dialing => tf(
            lang,
            StrKey::RemoteConnectingDialing,
            &[("host", host_display)],
        ),
        RemoteConnectStage::Authenticating => {
            t(lang, StrKey::RemoteConnectingAuthenticating).to_string()
        }
        RemoteConnectStage::Syncing => t(lang, StrKey::RemoteConnectingSyncing).to_string(),
        RemoteConnectStage::StartingLocal => {
            t(lang, StrKey::RemoteConnectingStartingLocal).to_string()
        }
    };

    let specs = vec![
        FooterBtnSpec {
            label: t(lang, StrKey::RemoteBtnSwitchToLocal).to_string(),
            target: ModalAction::SwitchToLocal,
            enabled: stage != RemoteConnectStage::StartingLocal,
            active: true,
            danger: false,
            ui_icon: None,
            min_w: 112.0,
        },
        FooterBtnSpec {
            label: t(lang, StrKey::CommonQuit).to_string(),
            target: ModalAction::QuitFromRemoteModal,
            enabled: true,
            active: false,
            danger: false,
            ui_icon: None,
            min_w: 76.0,
        },
    ];

    let preview_w = clamp_modal_rect(desired_w, 190.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let detail_lines =
        wrap_modal_text_with_advance(&stage_detail, preview_inner_w, detail_scale, ui_char_w);
    let btn_rows = footer_rows_needed(&specs, preview_inner_w, gap, ui_char_w);
    let buttons_block_h = (btn_rows as f32) * btn_h + (btn_rows.saturating_sub(1) as f32) * gap;
    let needed_h = (header_off
        + host_lh
        + progress_lh
        + (detail_lines.len().max(1) as f32) * detail_lh
        + 18.0
        + buttons_block_h
        + 14.0)
        .max(178.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_block_top = (modal_rect.bottom() - buttons_block_h - 14.0)
        .max(modal_rect.y + header_off + host_lh + progress_lh);

    let mut static_labels = Vec::new();
    let mut y = modal_rect.y + header_off;
    static_labels.push(ModalLabelVisual {
        x: modal_rect.x + pad,
        y,
        max_w: inner_w,
        text: host_display.to_string(),
        bold: false,
        muted: true,
        danger: false,
        scale: 0.84,
    });
    y += host_lh;

    let pct_label = format!("{progress_pct}%");
    let pct_w = (38.0 * ui.scale.max(1.0)).max(38.0);
    let bar_w = (inner_w - pct_w - 8.0).max(40.0);
    let static_progress_bars = vec![ModalProgressBarVisual {
        rect: RectF::new(modal_rect.x + pad, y + 3.0, bar_w, 8.0),
        progress: (f32::from(progress_pct) / 100.0).clamp(0.0, 1.0),
        danger: false,
        active: true,
    }];
    static_labels.push(ModalLabelVisual {
        x: modal_rect.x + pad + bar_w + 8.0,
        y: y - 1.0,
        max_w: pct_w,
        text: pct_label,
        bold: true,
        muted: false,
        danger: false,
        scale: 0.82,
    });
    y += progress_lh;

    for line in detail_lines {
        if y + detail_lh * 0.75 > btn_block_top - 4.0 {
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
            scale: detail_scale,
        });
        y += detail_lh;
    }

    let static_buttons = layout_footer_buttons(
        specs,
        modal_rect.x + pad,
        btn_block_top,
        inner_w,
        btn_h,
        gap,
        input.hovered_target,
        ui_char_w,
    );

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::RemoteConnectingTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars,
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
        font_preview_use_ui_font: false,
    }
}

fn build_remote_connect_failed_modal(
    input: &ModalLayoutInput<'_>,
    host_display: &str,
    summary: &str,
    detail: &str,
    retryable: bool,
    can_edit_url: bool,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let desired_w = (480.0 * ui.scale.clamp(1.0, 1.45)).max(480.0);
    let pad = 14.0_f32;
    let gap = 8.0_f32;
    let btn_h = ui.row_h;
    let summary_scale = 0.88_f32;
    let detail_scale = 0.82_f32;
    let summary_lh = ui.label_row_h.max(19.0);
    let detail_lh = ui.sub_label_h.max(17.0);
    let header_off = ui.header_h + 6.0;

    let mut specs = Vec::new();
    if retryable {
        specs.push(FooterBtnSpec {
            label: t(lang, StrKey::CommonRetry).to_string(),
            target: ModalAction::RetryRemoteConnect,
            enabled: true,
            active: false,
            danger: false,
            ui_icon: None,
            min_w: 76.0,
        });
    }
    if can_edit_url {
        specs.push(FooterBtnSpec {
            label: t(lang, StrKey::RemoteBtnEditUrl).to_string(),
            target: ModalAction::EditRemoteLoginUrl,
            enabled: true,
            active: false,
            danger: false,
            ui_icon: None,
            min_w: 84.0,
        });
    }
    specs.push(FooterBtnSpec {
        label: t(lang, StrKey::RemoteBtnSwitchToLocal).to_string(),
        target: ModalAction::SwitchToLocal,
        enabled: true,
        active: true,
        danger: false,
        ui_icon: None,
        min_w: 112.0,
    });
    specs.push(FooterBtnSpec {
        label: t(lang, StrKey::CommonQuit).to_string(),
        target: ModalAction::QuitFromRemoteModal,
        enabled: true,
        active: false,
        danger: true,
        ui_icon: None,
        min_w: 72.0,
    });

    let preview_w = clamp_modal_rect(desired_w, 210.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let summary_lines =
        wrap_modal_text_with_advance(summary, preview_inner_w, summary_scale, ui_char_w);
    let show_detail = !detail.trim().is_empty() && detail.trim() != summary.trim();
    let detail_lines = if show_detail {
        wrap_modal_text_with_advance(detail, preview_inner_w, detail_scale, ui_char_w)
    } else {
        Vec::new()
    };
    let btn_rows = footer_rows_needed(&specs, preview_inner_w, gap, ui_char_w);
    let buttons_block_h = (btn_rows as f32) * btn_h + (btn_rows.saturating_sub(1) as f32) * gap;
    let host_lh = ui.label_row_h.max(20.0);
    let body_h = host_lh
        + (summary_lines.len().max(1) as f32) * summary_lh
        + if detail_lines.is_empty() {
            0.0
        } else {
            4.0 + (detail_lines.len() as f32) * detail_lh
        };
    let needed_h = (header_off + body_h + 18.0 + buttons_block_h + 14.0).max(176.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_block_top = (modal_rect.bottom() - buttons_block_h - 14.0)
        .max(modal_rect.y + header_off + host_lh + summary_lh);

    let mut static_labels = Vec::new();
    let mut y = modal_rect.y + header_off;
    if !host_display.trim().is_empty() {
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: host_display.to_string(),
            bold: false,
            muted: true,
            danger: false,
            scale: 0.84,
        });
        y += host_lh;
    }
    for (idx, line) in summary_lines.into_iter().enumerate() {
        if idx > 0 && y + summary_lh * 0.75 > btn_block_top - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: true,
            scale: summary_scale,
        });
        y += summary_lh;
    }
    if !detail_lines.is_empty() {
        y += 4.0;
        for line in detail_lines {
            if y + detail_lh * 0.75 > btn_block_top - 4.0 {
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
                scale: detail_scale,
            });
            y += detail_lh;
        }
    }

    let static_buttons = layout_footer_buttons(
        specs,
        modal_rect.x + pad,
        btn_block_top,
        inner_w,
        btn_h,
        gap,
        input.hovered_target,
        ui_char_w,
    );

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::RemoteConnectFailedTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}

fn build_remote_server_stopped_modal(
    input: &ModalLayoutInput<'_>,
    host_display: &str,
    reason: RemoteStopReason,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let (title_key, body_key) = match reason {
        RemoteStopReason::HostStopped => {
            (StrKey::RemoteStoppedHostTitle, StrKey::RemoteStoppedHostBody)
        }
        RemoteStopReason::RemoteDisabled => (
            StrKey::RemoteStoppedDisabledTitle,
            StrKey::RemoteStoppedDisabledBody,
        ),
        RemoteStopReason::CredentialsRevoked => (
            StrKey::RemoteStoppedRevokedTitle,
            StrKey::RemoteStoppedRevokedBody,
        ),
    };

    let desired_w = (468.0 * ui.scale.clamp(1.0, 1.45)).max(468.0);
    let pad = 14.0_f32;
    let gap = 8.0_f32;
    let btn_h = ui.row_h;
    let body_scale = 0.88_f32;
    let body_lh = ui.label_row_h.max(19.0);
    let header_off = ui.header_h + 6.0;
    let host_lh = ui.label_row_h.max(20.0);

    let specs = vec![
        FooterBtnSpec {
            label: t(lang, StrKey::RemoteBtnLoginToRemote).to_string(),
            target: ModalAction::OpenRemoteLoginFromStopped,
            enabled: true,
            active: false,
            danger: false,
            ui_icon: Some(UiIconId::Globe),
            min_w: 120.0,
        },
        FooterBtnSpec {
            label: t(lang, StrKey::RemoteBtnSwitchToLocal).to_string(),
            target: ModalAction::SwitchToLocal,
            enabled: true,
            active: true,
            danger: false,
            ui_icon: None,
            min_w: 112.0,
        },
    ];

    let preview_w = clamp_modal_rect(desired_w, 190.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let body_lines =
        wrap_modal_text_with_advance(t(lang, body_key), preview_inner_w, body_scale, ui_char_w);
    let btn_rows = footer_rows_needed(&specs, preview_inner_w, gap, ui_char_w);
    let buttons_block_h = (btn_rows as f32) * btn_h + (btn_rows.saturating_sub(1) as f32) * gap;
    let needed_h = (header_off
        + host_lh
        + (body_lines.len().max(1) as f32) * body_lh
        + 18.0
        + buttons_block_h
        + 14.0)
        .max(174.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_block_top = (modal_rect.bottom() - buttons_block_h - 14.0)
        .max(modal_rect.y + header_off + host_lh + body_lh);

    let mut static_labels = Vec::new();
    let mut y = modal_rect.y + header_off;
    if !host_display.trim().is_empty() {
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: host_display.to_string(),
            bold: false,
            muted: true,
            danger: false,
            scale: 0.84,
        });
        y += host_lh;
    }
    for (idx, line) in body_lines.into_iter().enumerate() {
        if idx > 0 && y + body_lh * 0.75 > btn_block_top - 4.0 {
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
            scale: body_scale,
        });
        y += body_lh;
    }

    let static_buttons = layout_footer_buttons(
        specs,
        modal_rect.x + pad,
        btn_block_top,
        inner_w,
        btn_h,
        gap,
        input.hovered_target,
        ui_char_w,
    );

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, title_key).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}

fn build_remote_login_modal(
    input: &ModalLayoutInput<'_>,
    url_field: &TextFieldState,
    remember: bool,
    error_message: Option<&str>,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let desired_w = (480.0 * ui.scale.clamp(1.0, 1.45)).max(480.0);
    let pad = 14.0_f32;
    let gap = 8.0_f32;
    let header_h = ui.header_h;
    let field_h = ui.row_h;
    let btn_h = ui.row_h;
    let label_scale = 0.85_f32;
    let err_scale = 0.82_f32;
    let prompt_lh = ui.sub_label_h.max(18.0);
    let err_lh = (ui.cell_h * 0.82 + 4.0).round().max(16.0);

    let rem_lbl = t(lang, StrKey::RemoteLoginRememberCheckbox);
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let login_lbl = t(lang, StrKey::CommonLogin);

    let preview_w = clamp_modal_rect(desired_w, 210.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let prompt_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::RemoteLoginUrlLabel),
        preview_inner_w,
        label_scale,
        ui_char_w,
    );
    let err_text = error_message.or(url_field.error.as_deref());
    let err_lines = err_text
        .map(|e| wrap_modal_text_with_advance(e, preview_inner_w, err_scale, ui_char_w))
        .unwrap_or_default();

    let cb_w = measure_checkbox_width_scaled(rem_lbl, preview_inner_w, ui_char_w);
    let cancel_w =
        measure_button_width_scaled(cancel_lbl, false, 78.0, preview_inner_w * 0.45, ui_char_w);
    let login_w =
        measure_button_width_scaled(login_lbl, false, 82.0, preview_inner_w * 0.45, ui_char_w);
    let single_footer_row = cb_w + cancel_w + login_w + gap * 2.0 <= preview_inner_w + 0.5;
    let footer_block_h = if single_footer_row {
        btn_h
    } else {
        btn_h * 2.0 + gap
    };

    let err_h = if err_lines.is_empty() {
        0.0
    } else {
        6.0 + (err_lines.len() as f32) * err_lh
    };
    let needed_h = (header_h
        + 8.0
        + (prompt_lines.len().max(1) as f32) * prompt_lh
        + 4.0
        + field_h
        + err_h
        + 16.0
        + footer_block_h
        + 14.0)
        .max(182.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = (header_h - 12.0).clamp(22.0, 32.0);
    let close_button = (modal_rect.w >= 40.0).then(|| ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - close_sz - 8.0,
            modal_rect.y + (header_h - close_sz) * 0.5,
            close_sz,
            close_sz,
        ),
        label: String::new(),
        target: ModalAction::CancelRemoteLogin,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::CancelRemoteLogin),
        danger: false,
        ui_icon: Some(UiIconId::Close),
        checkbox: None,
    });

    let mut static_labels = Vec::new();
    let mut y = modal_rect.y + header_h + 8.0;
    for line in prompt_lines {
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: true,
            danger: false,
            scale: label_scale,
        });
        y += prompt_lh;
    }
    y += 4.0;

    let rev_lbl = if url_field.reveal_password {
        t(lang, StrKey::CommonHide)
    } else {
        t(lang, StrKey::CommonShow)
    };
    let rev_w =
        measure_button_width_scaled(rev_lbl, false, 54.0, (inner_w * 0.30).max(54.0), ui_char_w);
    let field_w = (inner_w - rev_w - 6.0).max(40.0);
    let reveal_button = Some(ModalButtonVisual {
        rect: RectF::new(modal_rect.x + pad + field_w + 6.0, y, rev_w, field_h),
        label: rev_lbl.to_string(),
        target: ModalAction::ToggleRemoteLoginReveal,
        enabled: true,
        active: url_field.reveal_password,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::ToggleRemoteLoginReveal),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });
    let static_fields = vec![ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, y, field_w, field_h),
        field: url_field.clone(),
        focused: true,
        target: ModalAction::RemoteLoginFocusUrl,
        reveal_button,
    }];
    y += field_h + 6.0;

    let footer_top = (modal_rect.bottom() - footer_block_h - 14.0).max(y + 4.0);
    for line in err_lines {
        if y + err_lh * 0.75 > footer_top - 2.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: true,
            scale: err_scale,
        });
        y += err_lh;
    }

    let mut static_buttons = Vec::with_capacity(3);
    if single_footer_row {
        let cb_rect = RectF::new(
            modal_rect.x + pad,
            footer_top,
            (inner_w - cancel_w - login_w - gap * 2.0).max(0.0),
            btn_h,
        );
        static_buttons.push(ModalButtonVisual {
            rect: cb_rect,
            label: rem_lbl.to_string(),
            target: ModalAction::ToggleRememberRemoteLogin,
            enabled: true,
            active: remember,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::ToggleRememberRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: Some(remember),
        });
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(
                modal_rect.right() - pad - login_w - cancel_w - gap,
                footer_top,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::CancelRemoteLogin,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::CancelRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: None,
        });
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - pad - login_w, footer_top, login_w, btn_h),
            label: login_lbl.to_string(),
            target: ModalAction::SubmitRemoteLogin,
            enabled: true,
            active: true,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::SubmitRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: None,
        });
    } else {
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(modal_rect.x + pad, footer_top, inner_w, btn_h),
            label: rem_lbl.to_string(),
            target: ModalAction::ToggleRememberRemoteLogin,
            enabled: true,
            active: remember,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::ToggleRememberRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: Some(remember),
        });
        let row2_y = footer_top + btn_h + gap;
        let max_each = ((inner_w - gap) * 0.5).max(0.0);
        let cw = cancel_w.min(max_each);
        let lw = login_w.min(max_each);
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - pad - lw - cw - gap, row2_y, cw, btn_h),
            label: cancel_lbl.to_string(),
            target: ModalAction::CancelRemoteLogin,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::CancelRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: None,
        });
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - pad - lw, row2_y, lw, btn_h),
            label: login_lbl.to_string(),
            target: ModalAction::SubmitRemoteLogin,
            enabled: true,
            active: true,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::SubmitRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: None,
        });
    }

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::RemoteLoginTitle).to_string(),
        close_button,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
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
        font_preview_use_ui_font: false,
    }
}
