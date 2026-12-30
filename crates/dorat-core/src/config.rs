use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml::Value as TomlValue;
use toml_edit::{ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value as EditValue};

use crate::i18n::{Language, LanguagePreference};
use crate::keybindings::{KeyActionId, KeyBinding, KeybindingsConfig};

pub const DEFAULT_THEME: &str = "light:Catppuccin Latte,dark:Catppuccin Mocha";
/// Bundled JetBrains Mono Regular display name (pinned first in Font Browser and default font).
pub const BUNDLED_FONT_REGULAR: &str = "JetBrains Mono Regular";
/// Bundled JetBrains Mono Bold display name (pinned second in Font Browser).
pub const BUNDLED_FONT_BOLD: &str = "JetBrains Mono Bold";
/// Ordered list of bundled fonts pinned at the top of the Font Browser above system fonts.
pub const BUNDLED_FONT_NAMES: &[&str] = &[BUNDLED_FONT_REGULAR, BUNDLED_FONT_BOLD];
pub const DEFAULT_FONT_SIZE: f32 = 13.0;
pub const MIN_FONT_SIZE: f32 = 6.0;
pub const MAX_FONT_SIZE: f32 = 96.0;
pub const DEFAULT_UI_FONT_SIZE: f32 = 13.0;
pub const MIN_UI_FONT_SIZE: f32 = 10.0;
pub const MAX_UI_FONT_SIZE: f32 = 32.0;
pub const DEFAULT_OPACITY: f32 = 1.0;
pub const MIN_OPACITY: f32 = 0.1;
pub const MAX_OPACITY: f32 = 1.0;
pub const DEFAULT_MINIMUM_CONTRAST: f32 = 1.0;
pub const MIN_MINIMUM_CONTRAST: f32 = 1.0;
pub const MAX_MINIMUM_CONTRAST: f32 = 21.0;
pub const DEFAULT_SCROLLBACK_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_SCROLLBACK_MAX_BYTES: usize = 1024 * 1024 * 1024;
pub const DEFAULT_HIGH_OUTPUT_THRESHOLD_BYTES_PER_SEC: u64 = 50 * 1024;
pub const DEFAULT_REMOTE_BIND_ADDR: &str = "127.0.0.1";
pub const DEFAULT_REMOTE_PORT: u16 = 31577;

pub const DEFAULT_HISTORY_ENABLED: bool = true;
pub const DEFAULT_HISTORY_ENCRYPT_SCROLLBACK: bool = false;
pub const DEFAULT_HISTORY_SCREEN_MAX_LINES: usize = 5_000;
pub const MAX_HISTORY_SCREEN_MAX_LINES: usize = 100_000;
pub const DEFAULT_HISTORY_SHELL_MAX_ENTRIES: usize = 2_000;
pub const MAX_HISTORY_SHELL_MAX_ENTRIES: usize = 50_000;
pub const SCREEN_HISTORY_BYTES_PER_LINE: usize = 1024;
pub const DEFAULT_SEARCH_URL_TEMPLATE: &str = "https://www.google.com/search?q={query}";
pub const MAX_SSH_HOST_TITLE_CHARS: usize = 128;
pub const MAX_SSH_HOST_COMMAND_BYTES: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshHostConfig {
    pub title: String,
    pub command: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshHostValidationError {
    Empty,
    InvalidChars,
    TooLong,
}

/// Validates and trims an SSH host quick-connect entry.
/// Rejects empty fields, CR/LF/NUL control characters, titles > 128 chars, and commands > 2048 bytes.
pub fn validate_and_normalize_ssh_host(
    title: &str,
    command: &str,
) -> Result<SshHostConfig, SshHostValidationError> {
    let title = title.trim();
    let command = command.trim();
    if title.is_empty() || command.is_empty() {
        return Err(SshHostValidationError::Empty);
    }
    if title.contains(['\r', '\n', '\0']) || command.contains(['\r', '\n', '\0']) {
        return Err(SshHostValidationError::InvalidChars);
    }
    if title.chars().count() > MAX_SSH_HOST_TITLE_CHARS
        || command.len() > MAX_SSH_HOST_COMMAND_BYTES
    {
        return Err(SshHostValidationError::TooLong);
    }
    Ok(SshHostConfig {
        title: title.to_string(),
        command: command.to_string(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationPolicy {
    Off,
    #[default]
    BlockedOnly,
    BlockedAndDone,
}

impl NotificationPolicy {
    pub const ALL: [Self; 3] = [Self::Off, Self::BlockedOnly, Self::BlockedAndDone];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::BlockedOnly => "blocked_only",
            Self::BlockedAndDone => "blocked_and_done",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "blocked_only" => Some(Self::BlockedOnly),
            "blocked_and_done" => Some(Self::BlockedAndDone),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    pub agent_policy: NotificationPolicy,
    pub task_policy: NotificationPolicy,
    #[serde(default = "default_true")]
    pub include_prompt_summary: bool,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            agent_policy: NotificationPolicy::BlockedOnly,
            task_policy: NotificationPolicy::BlockedOnly,
            include_prompt_summary: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskFamily {
    Prompts,
    Tests,
    Builds,
    Infra,
    Transfers,
}

impl TaskFamily {
    pub const ALL: [Self; 5] = [
        Self::Prompts,
        Self::Tests,
        Self::Builds,
        Self::Infra,
        Self::Transfers,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prompts => "prompts",
            Self::Tests => "tests",
            Self::Builds => "builds",
            Self::Infra => "infra",
            Self::Transfers => "transfers",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "prompts" => Some(Self::Prompts),
            "tests" => Some(Self::Tests),
            "builds" => Some(Self::Builds),
            "infra" => Some(Self::Infra),
            "transfers" => Some(Self::Transfers),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskDetectionConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub prompts: bool,
    #[serde(default = "default_true")]
    pub tests: bool,
    #[serde(default = "default_true")]
    pub builds: bool,
    #[serde(default = "default_true")]
    pub infra: bool,
    #[serde(default = "default_true")]
    pub transfers: bool,
}

impl Default for TaskDetectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            prompts: true,
            tests: true,
            builds: true,
            infra: true,
            transfers: true,
        }
    }
}

impl TaskDetectionConfig {
    pub const fn is_family_enabled(&self, family: TaskFamily) -> bool {
        match family {
            TaskFamily::Prompts => self.prompts,
            TaskFamily::Tests => self.tests,
            TaskFamily::Builds => self.builds,
            TaskFamily::Infra => self.infra,
            TaskFamily::Transfers => self.transfers,
        }
    }

    pub fn set_family_enabled(&mut self, family: TaskFamily, enabled: bool) {
        match family {
            TaskFamily::Prompts => self.prompts = enabled,
            TaskFamily::Tests => self.tests = enabled,
            TaskFamily::Builds => self.builds = enabled,
            TaskFamily::Infra => self.infra = enabled,
            TaskFamily::Transfers => self.transfers = enabled,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmCloseTabMode {
    Never,
    #[default]
    RunningProcess,
    Always,
}

impl ConfirmCloseTabMode {
    pub const ALL: [Self; 3] = [Self::Never, Self::RunningProcess, Self::Always];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::RunningProcess => "running_process",
            Self::Always => "always",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "never" => Some(Self::Never),
            "running_process" => Some(Self::RunningProcess),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerSavingMode {
    #[default]
    Auto,
    Off,
    Always,
}

impl PowerSavingMode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Off, Self::Always];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Always => "always",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "off" => Some(Self::Off),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorStyleConfig {
    #[default]
    Block,
    Bar,
    Underline,
    Hollow,
}

impl CursorStyleConfig {
    pub const ALL: [Self; 4] = [Self::Block, Self::Bar, Self::Underline, Self::Hollow];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Bar => "bar",
            Self::Underline => "underline",
            Self::Hollow => "hollow",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "block" => Some(Self::Block),
            "bar" => Some(Self::Bar),
            "underline" => Some(Self::Underline),
            "hollow" | "block_hollow" => Some(Self::Hollow),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorBlinkMode {
    #[default]
    Off,
    Blink,
    Breathing,
}

impl CursorBlinkMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Blink, Self::Breathing];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Blink => "blink",
            Self::Breathing => "breathing",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "blink" => Some(Self::Blink),
            "breathing" => Some(Self::Breathing),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    pub enabled: bool,
    #[serde(default)]
    pub encrypt_scrollback: bool,
    pub screen_max_lines: usize,
    pub shell_max_entries: usize,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_HISTORY_ENABLED,
            encrypt_scrollback: DEFAULT_HISTORY_ENCRYPT_SCROLLBACK,
            screen_max_lines: DEFAULT_HISTORY_SCREEN_MAX_LINES,
            shell_max_entries: DEFAULT_HISTORY_SHELL_MAX_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UrlClickMode {
    #[default]
    Smart,
    Direct,
    Modifier,
}

impl UrlClickMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Smart => "smart",
            Self::Direct => "direct",
            Self::Modifier => "modifier",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "smart" => Some(Self::Smart),
            "direct" => Some(Self::Direct),
            "modifier" => Some(Self::Modifier),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContentConfig {
    pub search_url_template: String,
    pub url_click_mode: UrlClickMode,
}

impl Default for ContentConfig {
    fn default() -> Self {
        Self {
            search_url_template: DEFAULT_SEARCH_URL_TEMPLATE.to_string(),
            url_click_mode: UrlClickMode::default(),
        }
    }
}

fn has_valid_punycode_labels(host: &str) -> bool {
    host.split('.').all(|label| {
        if label
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("xn--"))
        {
            let suffix = &label[4..];
            !suffix.is_empty()
                && !suffix.starts_with('-')
                && !suffix.ends_with('-')
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        } else {
            true
        }
    })
}

fn is_numeric_or_hex_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if label.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some(hex) = label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"))
    {
        return hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    false
}

/// Validates a search URL template under strict intersection rules shared with `web/js/window_view.js`:
/// non-empty, contains `{query}`, no Unicode control/whitespace characters, ASCII case-insensitive
/// `http://` or `https://` scheme, and an explicit valid `host[:port]` authority (rejecting `{}`/`@`,
/// non-ASCII/out-of-range ports, forbidden host characters, invalid `xn--` labels, and non-canonical
/// numeric/hex IPv4 hosts).
pub fn is_valid_search_url_template(template: &str) -> bool {
    let trimmed = template.trim();
    if trimmed.is_empty() || !trimmed.contains("{query}") {
        return false;
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some((scheme_raw, rest)) = trimmed.split_once("://") else {
        return false;
    };
    let default_port = if scheme_raw.eq_ignore_ascii_case("https") {
        443
    } else if scheme_raw.eq_ignore_ascii_case("http") {
        80
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    if authority.is_empty() || authority.contains(['{', '}', '@']) {
        return false;
    }
    let Some((host, _port)) = crate::security::parse_authority_host_port(authority, default_port)
    else {
        return false;
    };
    if !host.starts_with('[') {
        if host.bytes().any(|b| {
            matches!(
                b,
                b'[' | b']' | b'\\' | b'%' | b'<' | b'>' | b'"' | b'`' | b'^' | b'|'
            )
        }) {
            return false;
        }
        if !has_valid_punycode_labels(&host) {
            return false;
        }
        let stripped = host.strip_suffix('.').unwrap_or(&host);
        let last_label = stripped.rsplit('.').find(|s| !s.is_empty()).unwrap_or("");
        if is_numeric_or_hex_label(last_label) && host.parse::<std::net::Ipv4Addr>().is_err() {
            return false;
        }
    }
    true
}

fn default_ui_font_family() -> String {
    default_font_family().to_string()
}

fn default_ui_font_size() -> f32 {
    DEFAULT_UI_FONT_SIZE
}

fn default_minimum_contrast() -> f32 {
    DEFAULT_MINIMUM_CONTRAST
}

/// Controls whether macOS Option keys encode Meta/Alt (`ESC` prefix) for terminal input.
/// Local client preference only (excluded from `RemoteHostConfig`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MacosOptionAsAlt {
    False,
    True,
    #[default]
    Left,
    Right,
}

impl MacosOptionAsAlt {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::False => "false",
            Self::True => "true",
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "false" => Some(Self::False),
            "true" => Some(Self::True),
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            _ => None,
        }
    }
}

impl Serialize for MacosOptionAsAlt {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MacosOptionAsAlt {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct MacosOptionAsAltVisitor;

        impl serde::de::Visitor<'_> for MacosOptionAsAltVisitor {
            type Value = MacosOptionAsAlt;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a boolean or one of 'false', 'true', 'left', 'right'")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(if value {
                    MacosOptionAsAlt::True
                } else {
                    MacosOptionAsAlt::False
                })
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                MacosOptionAsAlt::parse(value).ok_or_else(|| {
                    E::custom(format!(
                        "expected 'false', 'true', 'left', 'right', or a boolean, got '{value}'"
                    ))
                })
            }
        }

        deserializer.deserialize_any(MacosOptionAsAltVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(default)]
    pub language: LanguagePreference,
    pub theme: String,
    pub font_family: String,
    pub font_size: f32,
    #[serde(default = "default_ui_font_family")]
    pub ui_font_family: String,
    #[serde(default = "default_ui_font_size")]
    pub ui_font_size: f32,
    pub opacity: f32,
    #[serde(default = "default_minimum_contrast")]
    pub minimum_contrast: f32,
    pub scrollback_max_bytes: usize,
    #[serde(default = "default_high_output_threshold_bytes_per_sec")]
    pub high_output_threshold_bytes_per_sec: u64,
    pub shell: Option<String>,
    #[serde(default)]
    pub confirm_close_tab: ConfirmCloseTabMode,
    #[serde(default)]
    pub power_saving_mode: PowerSavingMode,
    #[serde(default)]
    pub cursor_style: CursorStyleConfig,
    #[serde(default)]
    pub cursor_blink: CursorBlinkMode,
    #[serde(default = "default_true")]
    pub smooth_scroll: bool,
    #[serde(default)]
    pub macos_option_as_alt: MacosOptionAsAlt,
    pub history: HistoryConfig,
    #[serde(default)]
    pub notifications: NotificationsConfig,
    #[serde(default)]
    pub tasks: TaskDetectionConfig,
    pub content: ContentConfig,
    pub remote: RemoteConfig,
    pub keybindings: KeybindingsConfig,
    #[serde(default)]
    pub ssh_hosts: Vec<SshHostConfig>,
}

impl Config {
    /// Resolves the effective UI language (`Auto` probes OS locale; `Fixed` uses configured language).
    pub fn resolved_language(&self) -> Language {
        self.language.resolve()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: LanguagePreference::Auto,
            theme: DEFAULT_THEME.to_string(),
            font_family: default_font_family().to_string(),
            font_size: DEFAULT_FONT_SIZE,
            ui_font_family: default_font_family().to_string(),
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            opacity: DEFAULT_OPACITY,
            minimum_contrast: DEFAULT_MINIMUM_CONTRAST,
            scrollback_max_bytes: DEFAULT_SCROLLBACK_MAX_BYTES,
            high_output_threshold_bytes_per_sec: DEFAULT_HIGH_OUTPUT_THRESHOLD_BYTES_PER_SEC,
            shell: None,
            confirm_close_tab: ConfirmCloseTabMode::default(),
            power_saving_mode: PowerSavingMode::default(),
            cursor_style: CursorStyleConfig::default(),
            cursor_blink: CursorBlinkMode::default(),
            smooth_scroll: true,
            macos_option_as_alt: MacosOptionAsAlt::default(),
            history: HistoryConfig::default(),
            notifications: NotificationsConfig::default(),
            tasks: TaskDetectionConfig::default(),
            content: ContentConfig::default(),
            remote: RemoteConfig::default(),
            keybindings: KeybindingsConfig::default(),
            ssh_hosts: Vec::new(),
        }
    }
}

pub fn default_font_family() -> &'static str {
    BUNDLED_FONT_REGULAR
}

/// Returns `true` when `name` matches one of the bundled fonts pinned at the top of Font Browser.
pub fn is_bundled_font_name(name: &str) -> bool {
    let trimmed = name.trim();
    BUNDLED_FONT_NAMES
        .iter()
        .any(|&bundled| bundled.eq_ignore_ascii_case(trimmed))
}

/// Orders fonts with the bundled fonts pinned first (`JetBrains Mono Regular`,
/// `JetBrains Mono Bold`) followed by sorted, deduplicated system fonts.
pub fn order_available_fonts(
    system_fonts: impl IntoIterator<Item = String>,
    current_font: &str,
) -> Vec<String> {
    let mut system: Vec<String> = system_fonts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !is_bundled_font_name(s))
        .collect();

    let cur = current_font.trim();
    if !cur.is_empty()
        && !is_bundled_font_name(cur)
        && !system.iter().any(|s| s.eq_ignore_ascii_case(cur))
    {
        system.push(cur.to_string());
    }

    system.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    let mut deduped_system: Vec<String> = Vec::with_capacity(system.len());
    for font in system {
        if !deduped_system
            .last()
            .is_some_and(|prev| prev.eq_ignore_ascii_case(&font))
        {
            deduped_system.push(font);
        }
    }

    let mut ordered = Vec::with_capacity(BUNDLED_FONT_NAMES.len() + deduped_system.len());
    for &bundled in BUNDLED_FONT_NAMES {
        ordered.push(bundled.to_string());
    }
    ordered.extend(deduped_system);
    ordered
}

/// Computes the effective VT scrollback byte budget across server & client replicas so
/// `history.screen_max_lines` is never silently clipped by a smaller `scrollback_max_bytes`.
pub fn effective_scrollback_max_bytes(cfg: &Config) -> usize {
    cfg.scrollback_max_bytes
        .max(
            cfg.history
                .screen_max_lines
                .saturating_mul(SCREEN_HISTORY_BYTES_PER_LINE),
        )
        .min(MAX_SCROLLBACK_MAX_BYTES)
}

fn default_true() -> bool {
    true
}

fn default_high_output_threshold_bytes_per_sec() -> u64 {
    DEFAULT_HIGH_OUTPUT_THRESHOLD_BYTES_PER_SEC
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    pub enabled: bool,
    pub password: String,
    pub port: u16,
    #[serde(default = "default_true")]
    pub local_echo: bool,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            password: String::new(),
            port: DEFAULT_REMOTE_PORT,
            local_echo: true,
        }
    }
}

impl fmt::Debug for RemoteConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteConfig")
            .field("enabled", &self.enabled)
            .field("password", &"<redacted>")
            .field("port", &self.port)
            .field("local_echo", &self.local_echo)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigWarning {
    pub key: String,
    pub message: String,
}

impl fmt::Display for ConfigWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.key, self.message)
    }
}

#[derive(Clone, PartialEq)]
pub enum ConfigPatch {
    Language(LanguagePreference),
    Theme(String),
    FontFamily(String),
    FontSize(f32),
    UiFontFamily(String),
    UiFontSize(f32),
    Opacity(f32),
    MinimumContrast(f32),
    ScrollbackMaxBytes(usize),
    Shell(Option<String>),
    ConfirmCloseTab(ConfirmCloseTabMode),
    PowerSavingMode(PowerSavingMode),
    CursorStyle(CursorStyleConfig),
    CursorBlink(CursorBlinkMode),
    SmoothScroll(bool),
    HistoryEnabled(bool),
    HistoryEncryptScrollback(bool),
    HistoryScreenMaxLines(usize),
    HistoryShellMaxEntries(usize),
    AgentNotificationPolicy(NotificationPolicy),
    TaskNotificationPolicy(NotificationPolicy),
    IncludePromptSummary(bool),
    TaskDetectionEnabled(bool),
    TaskFamilyEnabled(TaskFamily, bool),
    SearchUrlTemplate(String),
    UrlClickMode(UrlClickMode),
    RemoteEnabled(bool),
    RemotePassword(String),
    RemotePort(u16),
    RemoteLocalEcho(bool),
    Keybinding(KeyActionId, Option<KeyBinding>),
    ResetAllKeybindings,
    SshHosts(Vec<SshHostConfig>),
}

impl fmt::Debug for ConfigPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Language(v) => f.debug_tuple("Language").field(v).finish(),
            Self::Theme(v) => f.debug_tuple("Theme").field(v).finish(),
            Self::FontFamily(v) => f.debug_tuple("FontFamily").field(v).finish(),
            Self::FontSize(v) => f.debug_tuple("FontSize").field(v).finish(),
            Self::UiFontFamily(v) => f.debug_tuple("UiFontFamily").field(v).finish(),
            Self::UiFontSize(v) => f.debug_tuple("UiFontSize").field(v).finish(),
            Self::Opacity(v) => f.debug_tuple("Opacity").field(v).finish(),
            Self::MinimumContrast(v) => f.debug_tuple("MinimumContrast").field(v).finish(),
            Self::ScrollbackMaxBytes(v) => f.debug_tuple("ScrollbackMaxBytes").field(v).finish(),
            Self::Shell(v) => f.debug_tuple("Shell").field(v).finish(),
            Self::ConfirmCloseTab(v) => f.debug_tuple("ConfirmCloseTab").field(v).finish(),
            Self::PowerSavingMode(v) => f.debug_tuple("PowerSavingMode").field(v).finish(),
            Self::CursorStyle(v) => f.debug_tuple("CursorStyle").field(v).finish(),
            Self::CursorBlink(v) => f.debug_tuple("CursorBlink").field(v).finish(),
            Self::SmoothScroll(v) => f.debug_tuple("SmoothScroll").field(v).finish(),
            Self::HistoryEnabled(v) => f.debug_tuple("HistoryEnabled").field(v).finish(),
            Self::HistoryEncryptScrollback(v) => {
                f.debug_tuple("HistoryEncryptScrollback").field(v).finish()
            }
            Self::HistoryScreenMaxLines(v) => {
                f.debug_tuple("HistoryScreenMaxLines").field(v).finish()
            }
            Self::HistoryShellMaxEntries(v) => {
                f.debug_tuple("HistoryShellMaxEntries").field(v).finish()
            }
            Self::AgentNotificationPolicy(v) => {
                f.debug_tuple("AgentNotificationPolicy").field(v).finish()
            }
            Self::TaskNotificationPolicy(v) => {
                f.debug_tuple("TaskNotificationPolicy").field(v).finish()
            }
            Self::IncludePromptSummary(v) => {
                f.debug_tuple("IncludePromptSummary").field(v).finish()
            }
            Self::TaskDetectionEnabled(v) => {
                f.debug_tuple("TaskDetectionEnabled").field(v).finish()
            }
            Self::TaskFamilyEnabled(fam, en) => f
                .debug_tuple("TaskFamilyEnabled")
                .field(fam)
                .field(en)
                .finish(),
            Self::SearchUrlTemplate(v) => f.debug_tuple("SearchUrlTemplate").field(v).finish(),
            Self::UrlClickMode(v) => f.debug_tuple("UrlClickMode").field(v).finish(),
            Self::RemoteEnabled(v) => f.debug_tuple("RemoteEnabled").field(v).finish(),
            Self::RemotePassword(_) => f
                .debug_tuple("RemotePassword")
                .field(&"[REDACTED]")
                .finish(),
            Self::RemotePort(v) => f.debug_tuple("RemotePort").field(v).finish(),
            Self::RemoteLocalEcho(v) => f.debug_tuple("RemoteLocalEcho").field(v).finish(),
            Self::Keybinding(action, binding) => {
                f.debug_tuple("Keybinding").field(action).field(binding).finish()
            }
            Self::ResetAllKeybindings => f.write_str("ResetAllKeybindings"),
            Self::SshHosts(v) => f.debug_tuple("SshHosts").field(v).finish(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigWriteError {
    #[error("config TOML syntax error: {0}")]
    SyntaxError(String),
    #[error("config I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Default configuration file path (`config_dir()/config.toml`).
pub fn default_config_path() -> PathBuf {
    crate::config_dir().join("config.toml")
}

/// Leniently loads `config.toml`:
/// - Missing file returns `(Config::default(), vec![])` with zero warnings.
/// - Syntax errors or I/O errors return `(Config::default(), warnings)`.
/// - Any invalid, mistyped, or out-of-range field falls back to its default and
///   records a `ConfigWarning` without blocking startup or panicking.
pub fn load_config_lenient(path: &Path) -> (Config, Vec<ConfigWarning>) {
    let text = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (Config::default(), Vec::new()),
        Err(e) => {
            return (
                Config::default(),
                vec![ConfigWarning {
                    key: "<file>".to_string(),
                    message: format!("failed to read config file: {e}"),
                }],
            );
        }
    };
    parse_config_lenient(&text)
}

/// Leniently parses TOML config text into `(Config, Vec<ConfigWarning>)`.
pub fn parse_config_lenient(text: &str) -> (Config, Vec<ConfigWarning>) {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let table: toml::Table = match text.parse() {
        Ok(t) => t,
        Err(e) => {
            return (
                Config::default(),
                vec![ConfigWarning {
                    key: "<syntax>".to_string(),
                    message: format!("TOML syntax error: {}", e.message()),
                }],
            );
        }
    };

    let mut cfg = Config::default();
    let mut warnings = Vec::new();

    for (key, val) in &table {
        match key.as_str() {
            "language" => match val.as_str() {
                Some(s) => match LanguagePreference::from_config_str(s) {
                    Some(pref) => cfg.language = pref,
                    None => push_warn(
                        &mut warnings,
                        "language",
                        "expected 'auto' or a supported language code (zh-CN, zh-TW, ja, ko, en, fr, de, es, ru)",
                    ),
                },
                None => push_warn(&mut warnings, "language", "expected a string"),
            },
            "theme" => match val.as_str() {
                Some(s) if !s.trim().is_empty() => cfg.theme = s.trim().to_string(),
                Some(_) => push_warn(&mut warnings, "theme", "must be a non-empty string"),
                None => push_warn(&mut warnings, "theme", "expected a string"),
            },
            "font_family" => match val.as_str() {
                Some(s) if !s.trim().is_empty() => cfg.font_family = s.trim().to_string(),
                Some(_) => push_warn(&mut warnings, "font_family", "must be a non-empty string"),
                None => push_warn(&mut warnings, "font_family", "expected a string"),
            },
            "font_size" => match as_f64(val) {
                Some(v)
                    if v.is_finite()
                        && (f64::from(MIN_FONT_SIZE)..=f64::from(MAX_FONT_SIZE)).contains(&v) =>
                {
                    cfg.font_size = v as f32;
                }
                Some(_) => push_warn(
                    &mut warnings,
                    "font_size",
                    format!("must be between {MIN_FONT_SIZE} and {MAX_FONT_SIZE}"),
                ),
                None => push_warn(&mut warnings, "font_size", "expected a number"),
            },
            "ui_font_family" => match val.as_str() {
                Some(s) if !s.trim().is_empty() => cfg.ui_font_family = s.trim().to_string(),
                Some(_) => {
                    cfg.ui_font_family = default_font_family().to_string();
                    push_warn(
                        &mut warnings,
                        "ui_font_family",
                        "must be a non-empty string",
                    );
                }
                None => push_warn(&mut warnings, "ui_font_family", "expected a string"),
            },
            "ui_font_size" => match as_f64(val) {
                Some(v)
                    if v.is_finite()
                        && (f64::from(MIN_UI_FONT_SIZE)..=f64::from(MAX_UI_FONT_SIZE))
                            .contains(&v) =>
                {
                    cfg.ui_font_size = v as f32;
                }
                Some(v) if v.is_finite() => {
                    cfg.ui_font_size = v
                        .clamp(f64::from(MIN_UI_FONT_SIZE), f64::from(MAX_UI_FONT_SIZE))
                        as f32;
                    push_warn(
                        &mut warnings,
                        "ui_font_size",
                        format!("clamped to range {MIN_UI_FONT_SIZE}..={MAX_UI_FONT_SIZE}"),
                    );
                }
                Some(_) => {
                    cfg.ui_font_size = DEFAULT_UI_FONT_SIZE;
                    push_warn(
                        &mut warnings,
                        "ui_font_size",
                        format!("must be a finite number between {MIN_UI_FONT_SIZE} and {MAX_UI_FONT_SIZE}"),
                    );
                }
                None => push_warn(&mut warnings, "ui_font_size", "expected a number"),
            },
            "opacity" => match as_f64(val) {
                Some(v)
                    if v.is_finite()
                        && (f64::from(MIN_OPACITY)..=f64::from(MAX_OPACITY)).contains(&v) =>
                {
                    cfg.opacity = v as f32;
                }
                Some(_) => push_warn(
                    &mut warnings,
                    "opacity",
                    format!("must be between {MIN_OPACITY} and {MAX_OPACITY}"),
                ),
                None => push_warn(&mut warnings, "opacity", "expected a number"),
            },
            "minimum_contrast" => match as_f64(val) {
                Some(v)
                    if v.is_finite()
                        && (f64::from(MIN_MINIMUM_CONTRAST)..=f64::from(MAX_MINIMUM_CONTRAST))
                            .contains(&v) =>
                {
                    cfg.minimum_contrast = v as f32;
                }
                Some(_) => push_warn(
                    &mut warnings,
                    "minimum_contrast",
                    format!("must be between {MIN_MINIMUM_CONTRAST} and {MAX_MINIMUM_CONTRAST}"),
                ),
                None => push_warn(&mut warnings, "minimum_contrast", "expected a number"),
            },
            "scrollback_max_bytes" => match val.as_integer() {
                Some(n) if n >= 0 && (n as u64) <= MAX_SCROLLBACK_MAX_BYTES as u64 => {
                    cfg.scrollback_max_bytes = n as usize;
                }
                Some(_) => push_warn(
                    &mut warnings,
                    "scrollback_max_bytes",
                    format!("must be an integer between 0 and {MAX_SCROLLBACK_MAX_BYTES}"),
                ),
                None => push_warn(&mut warnings, "scrollback_max_bytes", "expected an integer"),
            },
            "high_output_threshold_bytes_per_sec" => match val.as_integer() {
                Some(n) if n > 0 => {
                    cfg.high_output_threshold_bytes_per_sec = n as u64;
                }
                Some(_) => push_warn(
                    &mut warnings,
                    "high_output_threshold_bytes_per_sec",
                    "must be a positive integer",
                ),
                None => push_warn(
                    &mut warnings,
                    "high_output_threshold_bytes_per_sec",
                    "expected an integer",
                ),
            },
            "shell" => match val.as_str() {
                Some(s) => {
                    let trimmed = s.trim();
                    cfg.shell = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                }
                None => push_warn(&mut warnings, "shell", "expected a string"),
            },
            "confirm_close_tab" => match val.as_str() {
                Some(s) => match ConfirmCloseTabMode::parse(s) {
                    Some(mode) => cfg.confirm_close_tab = mode,
                    None => push_warn(
                        &mut warnings,
                        "confirm_close_tab",
                        "expected 'never', 'running_process', or 'always'",
                    ),
                },
                None => push_warn(&mut warnings, "confirm_close_tab", "expected a string"),
            },
            "power_saving_mode" => match val.as_str() {
                Some(s) => match PowerSavingMode::parse(s) {
                    Some(mode) => cfg.power_saving_mode = mode,
                    None => push_warn(
                        &mut warnings,
                        "power_saving_mode",
                        "expected 'auto', 'off', or 'always'",
                    ),
                },
                None => push_warn(&mut warnings, "power_saving_mode", "expected a string"),
            },
            "cursor_style" => match val.as_str() {
                Some(s) => match CursorStyleConfig::parse(s) {
                    Some(style) => cfg.cursor_style = style,
                    None => push_warn(
                        &mut warnings,
                        "cursor_style",
                        "expected 'block', 'bar', 'underline', or 'hollow'",
                    ),
                },
                None => push_warn(&mut warnings, "cursor_style", "expected a string"),
            },
            "cursor_blink" => match val.as_str() {
                Some(s) => match CursorBlinkMode::parse(s) {
                    Some(mode) => cfg.cursor_blink = mode,
                    None => push_warn(
                        &mut warnings,
                        "cursor_blink",
                        "expected 'off', 'blink', or 'breathing'",
                    ),
                },
                None => push_warn(&mut warnings, "cursor_blink", "expected a string"),
            },
            "smooth_scroll" => match val.as_bool() {
                Some(b) => cfg.smooth_scroll = b,
                None => push_warn(&mut warnings, "smooth_scroll", "expected a boolean"),
            },
            "macos_option_as_alt" => match val {
                TomlValue::Boolean(b) => {
                    cfg.macos_option_as_alt = if *b {
                        MacosOptionAsAlt::True
                    } else {
                        MacosOptionAsAlt::False
                    };
                }
                TomlValue::String(s) => match MacosOptionAsAlt::parse(s) {
                    Some(mode) => cfg.macos_option_as_alt = mode,
                    None => push_warn(
                        &mut warnings,
                        "macos_option_as_alt",
                        "expected 'false', 'true', 'left', 'right', or a boolean",
                    ),
                },
                _ => push_warn(
                    &mut warnings,
                    "macos_option_as_alt",
                    "expected 'false', 'true', 'left', 'right', or a boolean",
                ),
            },
            "history" => match val.as_table() {
                Some(history_table) => {
                    parse_history_lenient(history_table, &mut cfg.history, &mut warnings);
                }
                None => push_warn(&mut warnings, "history", "expected a [history] table"),
            },
            "notifications" => match val.as_table() {
                Some(notifications_table) => {
                    parse_notifications_lenient(
                        notifications_table,
                        &mut cfg.notifications,
                        &mut warnings,
                    );
                }
                None => push_warn(
                    &mut warnings,
                    "notifications",
                    "expected a [notifications] table",
                ),
            },
            "tasks" => match val.as_table() {
                Some(tasks_table) => {
                    parse_tasks_lenient(tasks_table, &mut cfg.tasks, &mut warnings);
                }
                None => push_warn(&mut warnings, "tasks", "expected a [tasks] table"),
            },
            "content" => match val.as_table() {
                Some(content_table) => {
                    parse_content_lenient(content_table, &mut cfg.content, &mut warnings);
                }
                None => push_warn(&mut warnings, "content", "expected a [content] table"),
            },
            "remote" => match val.as_table() {
                Some(remote_table) => {
                    parse_remote_lenient(remote_table, &mut cfg.remote, &mut warnings);
                }
                None => push_warn(&mut warnings, "remote", "expected a [remote] table"),
            },
            "keybindings" => match val.as_table() {
                Some(kb_table) => {
                    parse_keybindings_lenient(kb_table, &mut cfg.keybindings, &mut warnings);
                }
                None => push_warn(
                    &mut warnings,
                    "keybindings",
                    "expected a [keybindings] table",
                ),
            },
            "ssh_hosts" => {
                parse_ssh_hosts_lenient(val, &mut cfg.ssh_hosts, &mut warnings);
            }
            unknown => push_warn(
                &mut warnings,
                unknown,
                "unknown configuration key (ignored)",
            ),
        }
    }

    (cfg, warnings)
}

fn parse_history_lenient(
    table: &toml::Table,
    history: &mut HistoryConfig,
    warnings: &mut Vec<ConfigWarning>,
) {
    for (key, val) in table {
        match key.as_str() {
            "enabled" => match val.as_bool() {
                Some(b) => history.enabled = b,
                None => push_warn(warnings, "history.enabled", "expected a boolean"),
            },
            "encrypt_scrollback" => match val.as_bool() {
                Some(b) => history.encrypt_scrollback = b,
                None => push_warn(
                    warnings,
                    "history.encrypt_scrollback",
                    "expected a boolean",
                ),
            },
            "screen_max_lines" => match val.as_integer() {
                Some(n) if n >= 0 && (n as u64) <= MAX_HISTORY_SCREEN_MAX_LINES as u64 => {
                    history.screen_max_lines = n as usize;
                }
                Some(_) => push_warn(
                    warnings,
                    "history.screen_max_lines",
                    format!("must be an integer between 0 and {MAX_HISTORY_SCREEN_MAX_LINES}"),
                ),
                None => push_warn(warnings, "history.screen_max_lines", "expected an integer"),
            },
            "shell_max_entries" => match val.as_integer() {
                Some(n) if n >= 0 && (n as u64) <= MAX_HISTORY_SHELL_MAX_ENTRIES as u64 => {
                    history.shell_max_entries = n as usize;
                }
                Some(_) => push_warn(
                    warnings,
                    "history.shell_max_entries",
                    format!("must be an integer between 0 and {MAX_HISTORY_SHELL_MAX_ENTRIES}"),
                ),
                None => push_warn(warnings, "history.shell_max_entries", "expected an integer"),
            },
            unknown => push_warn(
                warnings,
                format!("history.{unknown}"),
                "unknown configuration key (ignored)",
            ),
        }
    }
}

fn parse_notifications_lenient(
    table: &toml::Table,
    notifications: &mut NotificationsConfig,
    warnings: &mut Vec<ConfigWarning>,
) {
    for (key, val) in table {
        match key.as_str() {
            "agent_policy" => match val.as_str() {
                Some(s) => match NotificationPolicy::parse(s) {
                    Some(policy) => notifications.agent_policy = policy,
                    None => push_warn(
                        warnings,
                        "notifications.agent_policy",
                        "expected 'off', 'blocked_only', or 'blocked_and_done'",
                    ),
                },
                None => push_warn(warnings, "notifications.agent_policy", "expected a string"),
            },
            "task_policy" => match val.as_str() {
                Some(s) => match NotificationPolicy::parse(s) {
                    Some(policy) => notifications.task_policy = policy,
                    None => push_warn(
                        warnings,
                        "notifications.task_policy",
                        "expected 'off', 'blocked_only', or 'blocked_and_done'",
                    ),
                },
                None => push_warn(warnings, "notifications.task_policy", "expected a string"),
            },
            "include_prompt_summary" => match val.as_bool() {
                Some(b) => notifications.include_prompt_summary = b,
                None => push_warn(
                    warnings,
                    "notifications.include_prompt_summary",
                    "expected a boolean",
                ),
            },
            unknown => push_warn(
                warnings,
                format!("notifications.{unknown}"),
                "unknown configuration key (ignored)",
            ),
        }
    }
}

fn parse_tasks_lenient(
    table: &toml::Table,
    tasks: &mut TaskDetectionConfig,
    warnings: &mut Vec<ConfigWarning>,
) {
    for (key, val) in table {
        match key.as_str() {
            "enabled" => match val.as_bool() {
                Some(b) => tasks.enabled = b,
                None => push_warn(warnings, "tasks.enabled", "expected a boolean"),
            },
            "prompts" => match val.as_bool() {
                Some(b) => tasks.prompts = b,
                None => push_warn(warnings, "tasks.prompts", "expected a boolean"),
            },
            "tests" => match val.as_bool() {
                Some(b) => tasks.tests = b,
                None => push_warn(warnings, "tasks.tests", "expected a boolean"),
            },
            "builds" => match val.as_bool() {
                Some(b) => tasks.builds = b,
                None => push_warn(warnings, "tasks.builds", "expected a boolean"),
            },
            "infra" => match val.as_bool() {
                Some(b) => tasks.infra = b,
                None => push_warn(warnings, "tasks.infra", "expected a boolean"),
            },
            "transfers" => match val.as_bool() {
                Some(b) => tasks.transfers = b,
                None => push_warn(warnings, "tasks.transfers", "expected a boolean"),
            },
            unknown => push_warn(
                warnings,
                format!("tasks.{unknown}"),
                "unknown configuration key (ignored)",
            ),
        }
    }
}

fn parse_ssh_hosts_lenient(
    val: &TomlValue,
    ssh_hosts: &mut Vec<SshHostConfig>,
    warnings: &mut Vec<ConfigWarning>,
) {
    let Some(items) = val.as_array() else {
        push_warn(warnings, "ssh_hosts", "expected an array of [[ssh_hosts]] tables");
        return;
    };
    for (idx, item) in items.iter().enumerate() {
        let entry_key = format!("ssh_hosts[{idx}]");
        let Some(tbl) = item.as_table() else {
            push_warn(warnings, entry_key, "expected a table with 'title' and 'command'");
            continue;
        };
        let Some(title) = tbl.get("title").and_then(|v| v.as_str()) else {
            push_warn(warnings, entry_key, "missing or non-string 'title'");
            continue;
        };
        let Some(command) = tbl.get("command").and_then(|v| v.as_str()) else {
            push_warn(warnings, entry_key, "missing or non-string 'command'");
            continue;
        };
        match validate_and_normalize_ssh_host(title, command) {
            Ok(host) => ssh_hosts.push(host),
            Err(SshHostValidationError::Empty) => {
                push_warn(warnings, entry_key, "'title' and 'command' must be non-empty");
            }
            Err(SshHostValidationError::InvalidChars) => {
                push_warn(
                    warnings,
                    entry_key,
                    "'title' and 'command' must not contain newline or NUL characters",
                );
            }
            Err(SshHostValidationError::TooLong) => {
                push_warn(
                    warnings,
                    entry_key,
                    format!(
                        "'title' must be <= {MAX_SSH_HOST_TITLE_CHARS} chars and 'command' <= {MAX_SSH_HOST_COMMAND_BYTES} bytes"
                    ),
                );
            }
        }
    }
}

fn parse_content_lenient(
    table: &toml::Table,
    content: &mut ContentConfig,
    warnings: &mut Vec<ConfigWarning>,
) {
    for (key, val) in table {
        match key.as_str() {
            "search_url_template" => match val.as_str() {
                Some(s) if is_valid_search_url_template(s) => {
                    content.search_url_template = s.trim().to_string();
                }
                Some(_) => push_warn(
                    warnings,
                    "content.search_url_template",
                    "must be an http(s) URL containing '{query}'",
                ),
                None => push_warn(
                    warnings,
                    "content.search_url_template",
                    "expected a string",
                ),
            },
            "url_click_mode" => match val.as_str() {
                Some(s) => match UrlClickMode::parse(s) {
                    Some(mode) => content.url_click_mode = mode,
                    None => push_warn(
                        warnings,
                        "content.url_click_mode",
                        "expected 'smart', 'direct', or 'modifier'",
                    ),
                },
                None => push_warn(warnings, "content.url_click_mode", "expected a string"),
            },
            unknown => push_warn(
                warnings,
                format!("content.{unknown}"),
                "unknown configuration key (ignored)",
            ),
        }
    }
}

fn parse_keybindings_lenient(
    table: &toml::Table,
    keybindings: &mut KeybindingsConfig,
    warnings: &mut Vec<ConfigWarning>,
) {
    let mut explicit = BTreeMap::new();
    let mut legacy_reset: Option<Option<KeyBinding>> = None;

    for (key, val) in table {
        if key == "reset_terminal" {
            match val.as_str() {
                Some(s) => match KeyBinding::parse(s) {
                    Ok(parsed) => legacy_reset = Some(parsed),
                    Err(msg) => push_warn(warnings, "keybindings.reset_terminal", msg),
                },
                None => push_warn(
                    warnings,
                    "keybindings.reset_terminal",
                    "expected a shortcut string",
                ),
            }
            continue;
        }
        let Some(action) = KeyActionId::from_toml_key(key) else {
            push_warn(
                warnings,
                format!("keybindings.{key}"),
                "unknown keybinding action (ignored)",
            );
            continue;
        };
        match val.as_str() {
            Some(s) => match KeyBinding::parse(s) {
                Ok(parsed) => {
                    explicit.insert(action, parsed);
                }
                Err(msg) => push_warn(warnings, format!("keybindings.{key}"), msg),
            },
            None => push_warn(
                warnings,
                format!("keybindings.{key}"),
                "expected a shortcut string",
            ),
        }
    }

    let is_macos = cfg!(target_os = "macos");
    keybindings.bindings =
        KeybindingsConfig::resolve_with_legacy(&explicit, legacy_reset, keybindings, is_macos);
}

fn parse_remote_lenient(
    table: &toml::Table,
    remote: &mut RemoteConfig,
    warnings: &mut Vec<ConfigWarning>,
) {
    for (key, val) in table {
        match key.as_str() {
            "enabled" => match val.as_bool() {
                Some(b) => remote.enabled = b,
                None => push_warn(warnings, "remote.enabled", "expected a boolean"),
            },
            "password" => match val.as_str() {
                Some(s) => remote.password = s.to_string(),
                // Never include the offending value in warnings to avoid secret leaks.
                None => push_warn(warnings, "remote.password", "expected a string"),
            },
            "port" => match val.as_integer() {
                Some(p) if (1..=65535).contains(&p) => remote.port = p as u16,
                Some(_) => push_warn(warnings, "remote.port", "must be an integer in 1..=65535"),
                None => push_warn(warnings, "remote.port", "expected an integer"),
            },
            "local_echo" => match val.as_bool() {
                Some(b) => remote.local_echo = b,
                None => push_warn(warnings, "remote.local_echo", "expected a boolean"),
            },
            // Silently ignore legacy removed keys (local listen is strictly 127.0.0.1; no proxy config).
            "bind_addr" | "trusted_proxy" | "trusted_proxy_cidrs" | "allow_insecure_http" => {}
            unknown => push_warn(
                warnings,
                format!("remote.{unknown}"),
                "unknown configuration key (ignored)",
            ),
        }
    }
}

fn as_f64(val: &TomlValue) -> Option<f64> {
    match val {
        TomlValue::Float(f) => Some(*f),
        TomlValue::Integer(i) => Some(*i as f64),
        _ => None,
    }
}

fn push_warn(warnings: &mut Vec<ConfigWarning>, key: impl Into<String>, msg: impl Into<String>) {
    warnings.push(ConfigWarning {
        key: key.into(),
        message: msg.into(),
    });
}

/// Atomically updates `path` in-place using `toml_edit::DocumentMut`, preserving comments
/// and formatting, while materializing all missing keys/tables from `Config::default()`.
pub fn update_config_in_place(path: &Path, patch: ConfigPatch) -> Result<(), ConfigWriteError> {
    update_config_in_place_batch(path, &Config::default(), &[patch])
}

/// Single atomic config writer used for both initial full materialization (`patches = &[]`)
/// and batched UI updates:
/// - If `path` exists with a TOML syntax error, returns `Err(ConfigWriteError::SyntaxError(_))`
///   and NEVER modifies the file.
/// - If `path` does not exist, initializes a clean grouped template and creates parent directories.
/// - Materializes every missing top-level key and `[history]` / `[content]` / `[remote]` /
///   `[keybindings]` key from `cfg_defaults` WITHOUT overwriting existing values (including
///   explicit `""` unbound keybindings) or user comments.
/// - Applies every patch in `patches` in order while preserving inline comments/decor.
/// - Writes via a same-directory temporary file + `sync_all()` + atomic `rename`.
/// - On Unix, enforces `0o600` permissions whenever the resulting `remote.password` is non-empty.
pub fn update_config_in_place_batch(
    path: &Path,
    cfg_defaults: &Config,
    patches: &[ConfigPatch],
) -> Result<(), ConfigWriteError> {
    #[cfg(unix)]
    let existing_mode: Option<u32> = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o777)
    };

    let mut doc = match fs::read_to_string(path) {
        Ok(existing) => {
            let clean = existing.strip_prefix('\u{FEFF}').unwrap_or(&existing);
            clean
                .parse::<DocumentMut>()
                .map_err(|e| ConfigWriteError::SyntaxError(e.message().to_string()))?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => new_default_document(),
        Err(e) => return Err(ConfigWriteError::Io(e)),
    };

    materialize_missing_defaults(&mut doc, cfg_defaults);
    for patch in patches {
        apply_patch(&mut doc, patch.clone());
    }

    let has_password = doc_has_non_empty_remote_password(&doc);
    let rendered = doc.to_string();

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_string());

    let (tmp_path, mut tmp_file) = create_unique_temp_file(parent, &file_name, has_password)?;

    let write_result = (|| -> io::Result<()> {
        tmp_file.write_all(rendered.as_bytes())?;
        tmp_file.sync_all()?;
        Ok(())
    })();

    drop(tmp_file);

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigWriteError::Io(e));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let target_mode = if has_password {
            Some(0o600)
        } else {
            existing_mode
        };
        if let Some(mode) = target_mode
            && let Err(e) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode))
        {
            let _ = fs::remove_file(&tmp_path);
            return Err(ConfigWriteError::Io(e));
        }
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigWriteError::Io(e));
    }

    Ok(())
}

/// Ensures `cfg.remote.password` is populated with a high-strength 32-character password and
/// persisted to `path`.
///
/// - If `cfg.remote.password` is already non-empty, returns `Ok(false)` without touching disk.
/// - Fails closed when `path` already exists and is read-only or not writable by the current
///   process (leaving `cfg.remote.password` empty), because Unix atomic `rename` can otherwise
///   replace a `0o444` file inside a writable directory.
/// - Otherwise generates a new 32-char URL-safe password, atomically persists it (`0o600` on
///   Unix), updates `cfg.remote.password`, and returns `Ok(true)`.
pub fn ensure_remote_password_populated(
    path: &Path,
    cfg: &mut Config,
) -> Result<bool, ConfigWriteError> {
    if !cfg.remote.password.is_empty() {
        return Ok(false);
    }

    match fs::metadata(path) {
        Ok(meta) => {
            if meta.permissions().readonly() {
                return Err(ConfigWriteError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "config.toml is read-only",
                )));
            }
            if let Err(err) = OpenOptions::new().write(true).open(path) {
                return Err(ConfigWriteError::Io(
                    if err.kind() == io::ErrorKind::PermissionDenied {
                        io::Error::new(io::ErrorKind::PermissionDenied, "config.toml is read-only")
                    } else {
                        err
                    },
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(ConfigWriteError::Io(e)),
    }

    let pw = crate::security::generate_remote_password()
        .map_err(|e| ConfigWriteError::Io(io::Error::other(e.to_string())))?;
    update_config_in_place_batch(path, cfg, &[ConfigPatch::RemotePassword(pw.clone())])?;
    cfg.remote.password = pw;
    Ok(true)
}

fn new_default_document() -> DocumentMut {
    let template = "\
# dorat configuration

[history]

[notifications]

[tasks]

[content]

[remote]

[keybindings]
";
    template
        .parse::<DocumentMut>()
        .unwrap_or_else(|_| DocumentMut::new())
}

fn materialize_missing_defaults(doc: &mut DocumentMut, defaults: &Config) {
    let root = doc.as_table_mut();
    insert_root_if_missing(
        root,
        "language",
        EditValue::from(defaults.language.as_config_str()),
    );
    insert_root_if_missing(root, "theme", EditValue::from(defaults.theme.as_str()));
    insert_root_if_missing(
        root,
        "font_family",
        EditValue::from(defaults.font_family.as_str()),
    );
    insert_root_if_missing(
        root,
        "font_size",
        EditValue::from(clean_f32_to_f64(defaults.font_size)),
    );
    insert_root_if_missing(
        root,
        "ui_font_family",
        EditValue::from(defaults.ui_font_family.as_str()),
    );
    insert_root_if_missing(
        root,
        "ui_font_size",
        EditValue::from(clean_f32_to_f64(defaults.ui_font_size)),
    );
    insert_root_if_missing(
        root,
        "opacity",
        EditValue::from(clean_f32_to_f64(defaults.opacity)),
    );
    insert_root_if_missing(
        root,
        "minimum_contrast",
        EditValue::from(clean_f32_to_f64(defaults.minimum_contrast)),
    );
    insert_root_if_missing(
        root,
        "scrollback_max_bytes",
        EditValue::from(defaults.scrollback_max_bytes.min(MAX_SCROLLBACK_MAX_BYTES) as i64),
    );
    insert_root_if_missing(
        root,
        "shell",
        EditValue::from(defaults.shell.as_deref().unwrap_or("")),
    );
    insert_root_if_missing(
        root,
        "confirm_close_tab",
        EditValue::from(defaults.confirm_close_tab.as_str()),
    );
    insert_root_if_missing(
        root,
        "power_saving_mode",
        EditValue::from(defaults.power_saving_mode.as_str()),
    );
    insert_root_if_missing(
        root,
        "cursor_style",
        EditValue::from(defaults.cursor_style.as_str()),
    );
    insert_root_if_missing(
        root,
        "cursor_blink",
        EditValue::from(defaults.cursor_blink.as_str()),
    );
    insert_root_if_missing(
        root,
        "smooth_scroll",
        EditValue::from(defaults.smooth_scroll),
    );
    insert_root_if_missing(
        root,
        "macos_option_as_alt",
        EditValue::from(defaults.macos_option_as_alt.as_str()),
    );
    if let Some(b) = root.get("macos_option_as_alt").and_then(|v| v.as_bool()) {
        set_table_value_preserving_decor(
            root,
            "macos_option_as_alt",
            EditValue::from(if b { "true" } else { "false" }),
        );
    }

    // [history]
    insert_section_key_if_missing(
        doc,
        "history",
        "enabled",
        EditValue::from(defaults.history.enabled),
    );
    insert_section_key_if_missing(
        doc,
        "history",
        "encrypt_scrollback",
        EditValue::from(defaults.history.encrypt_scrollback),
    );
    insert_section_key_if_missing(
        doc,
        "history",
        "screen_max_lines",
        EditValue::from(
            defaults
                .history
                .screen_max_lines
                .min(MAX_HISTORY_SCREEN_MAX_LINES) as i64,
        ),
    );
    insert_section_key_if_missing(
        doc,
        "history",
        "shell_max_entries",
        EditValue::from(
            defaults
                .history
                .shell_max_entries
                .min(MAX_HISTORY_SHELL_MAX_ENTRIES) as i64,
        ),
    );

    // [notifications]
    insert_section_key_if_missing(
        doc,
        "notifications",
        "agent_policy",
        EditValue::from(defaults.notifications.agent_policy.as_str()),
    );
    insert_section_key_if_missing(
        doc,
        "notifications",
        "task_policy",
        EditValue::from(defaults.notifications.task_policy.as_str()),
    );
    insert_section_key_if_missing(
        doc,
        "notifications",
        "include_prompt_summary",
        EditValue::from(defaults.notifications.include_prompt_summary),
    );

    // [tasks]
    insert_section_key_if_missing(
        doc,
        "tasks",
        "enabled",
        EditValue::from(defaults.tasks.enabled),
    );
    insert_section_key_if_missing(
        doc,
        "tasks",
        "prompts",
        EditValue::from(defaults.tasks.prompts),
    );
    insert_section_key_if_missing(doc, "tasks", "tests", EditValue::from(defaults.tasks.tests));
    insert_section_key_if_missing(
        doc,
        "tasks",
        "builds",
        EditValue::from(defaults.tasks.builds),
    );
    insert_section_key_if_missing(doc, "tasks", "infra", EditValue::from(defaults.tasks.infra));
    insert_section_key_if_missing(
        doc,
        "tasks",
        "transfers",
        EditValue::from(defaults.tasks.transfers),
    );

    // [content]
    insert_section_key_if_missing(
        doc,
        "content",
        "search_url_template",
        EditValue::from(defaults.content.search_url_template.as_str()),
    );
    insert_section_key_if_missing(
        doc,
        "content",
        "url_click_mode",
        EditValue::from(defaults.content.url_click_mode.as_str()),
    );

    // [remote] — local listen is strictly 127.0.0.1; remove any legacy bind/proxy keys on write.
    insert_section_key_if_missing(
        doc,
        "remote",
        "enabled",
        EditValue::from(defaults.remote.enabled),
    );
    insert_section_key_if_missing(
        doc,
        "remote",
        "password",
        EditValue::from(defaults.remote.password.as_str()),
    );
    insert_section_key_if_missing(
        doc,
        "remote",
        "port",
        EditValue::from(i64::from(defaults.remote.port.max(1))),
    );
    insert_section_key_if_missing(
        doc,
        "remote",
        "local_echo",
        EditValue::from(defaults.remote.local_echo),
    );
    for legacy_key in [
        "bind_addr",
        "trusted_proxy",
        "trusted_proxy_cidrs",
        "allow_insecure_http",
    ] {
        remove_section_key_if_present(doc, "remote", legacy_key);
    }

    // [keybindings] — migrate legacy `reset_terminal` before materializing missing defaults,
    // honoring explicit-binding precedence and strictly preserving existing keys (incl. `""`).
    let (explicit_kb, legacy_reset) = {
        let mut explicit = BTreeMap::new();
        let mut legacy = None;
        let collect = |k: &str, v: &EditValue, explicit: &mut BTreeMap<_, _>, legacy: &mut Option<_>| {
            let Some(s) = v.as_str() else { return };
            let Ok(parsed) = KeyBinding::parse(s) else { return };
            if k == "reset_terminal" {
                *legacy = Some(parsed);
            } else if let Some(action) = KeyActionId::from_toml_key(k) {
                explicit.insert(action, parsed);
            }
        };
        if let Some(item) = doc.as_table().get("keybindings") {
            if let Some(tbl) = item.as_table() {
                for (k, it) in tbl.iter() {
                    if let Some(v) = it.as_value() {
                        collect(k, v, &mut explicit, &mut legacy);
                    }
                }
            } else if let Some(inline) = item.as_inline_table() {
                for (k, v) in inline.iter() {
                    collect(k, v, &mut explicit, &mut legacy);
                }
            }
        }
        (explicit, legacy)
    };
    let resolved_kb = KeybindingsConfig::resolve_with_legacy(
        &explicit_kb,
        legacy_reset,
        &defaults.keybindings,
        cfg!(target_os = "macos"),
    );
    if legacy_reset.is_some() {
        remove_section_key_if_present(doc, "keybindings", "reset_terminal");
    }
    for action in KeyActionId::ALL {
        let val = KeyBinding::format_toml_opt(resolved_kb.get(&action).copied().flatten());
        insert_section_key_if_missing(doc, "keybindings", action.toml_key(), EditValue::from(val));
    }
}

fn insert_root_if_missing(root: &mut Table, key: &str, val: EditValue) {
    if !root.contains_key(key) {
        root.insert(key, toml_edit::value(val));
    }
}

fn insert_section_key_if_missing(
    doc: &mut DocumentMut,
    section: &str,
    key: &str,
    val: EditValue,
) {
    let root = doc.as_table_mut();
    if !root.contains_key(section) {
        root.insert(section, Item::Table(Table::new()));
    }
    if let Some(item) = root.get_mut(section) {
        if let Some(tbl) = item.as_table_mut() {
            if !tbl.contains_key(key) {
                tbl.insert(key, toml_edit::value(val));
            }
        } else if let Some(inline) = item.as_inline_table_mut()
            && !inline.contains_key(key)
        {
            inline.insert(key, val);
        }
    }
}

fn set_section_value_preserving_decor(
    doc: &mut DocumentMut,
    section: &str,
    key: &str,
    val: EditValue,
) {
    let root = doc.as_table_mut();
    if let Some(item) = root.get_mut(section) {
        if let Some(tbl) = item.as_table_mut() {
            set_table_value_preserving_decor(tbl, key, val);
            return;
        }
        if let Some(inline) = item.as_inline_table_mut() {
            set_inline_value_preserving_decor(inline, key, val);
            return;
        }
    }
    let mut tbl = Table::new();
    tbl.insert(key, toml_edit::value(val));
    root.insert(section, Item::Table(tbl));
}

fn remove_section_key_if_present(doc: &mut DocumentMut, section: &str, key: &str) {
    if let Some(item) = doc.as_table_mut().get_mut(section) {
        if let Some(tbl) = item.as_table_mut() {
            tbl.remove(key);
        } else if let Some(inline) = item.as_inline_table_mut() {
            inline.remove(key);
        }
    }
}

fn apply_patch(doc: &mut DocumentMut, patch: ConfigPatch) {
    match patch {
        ConfigPatch::Language(pref) => {
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "language",
                EditValue::from(pref.as_config_str()),
            );
        }
        ConfigPatch::Theme(val) => {
            set_table_value_preserving_decor(doc.as_table_mut(), "theme", EditValue::from(val));
        }
        ConfigPatch::FontFamily(val) => {
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "font_family",
                EditValue::from(val),
            );
        }
        ConfigPatch::FontSize(val) => {
            let clamped = if val.is_finite() {
                val.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
            } else {
                DEFAULT_FONT_SIZE
            };
            let num = clean_f32_to_f64(clamped);
            set_table_value_preserving_decor(doc.as_table_mut(), "font_size", EditValue::from(num));
        }
        ConfigPatch::UiFontFamily(val) => {
            let trimmed = val.trim();
            let effective = if trimmed.is_empty() {
                default_font_family()
            } else {
                trimmed
            };
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "ui_font_family",
                EditValue::from(effective),
            );
        }
        ConfigPatch::UiFontSize(val) => {
            let clamped = if val.is_finite() {
                val.clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE)
            } else {
                DEFAULT_UI_FONT_SIZE
            };
            let num = clean_f32_to_f64(clamped);
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "ui_font_size",
                EditValue::from(num),
            );
        }
        ConfigPatch::Opacity(val) => {
            let clamped = if val.is_finite() {
                val.clamp(MIN_OPACITY, MAX_OPACITY)
            } else {
                DEFAULT_OPACITY
            };
            let num = clean_f32_to_f64(clamped);
            set_table_value_preserving_decor(doc.as_table_mut(), "opacity", EditValue::from(num));
        }
        ConfigPatch::MinimumContrast(val) => {
            let clamped = if val.is_finite() {
                val.clamp(MIN_MINIMUM_CONTRAST, MAX_MINIMUM_CONTRAST)
            } else {
                DEFAULT_MINIMUM_CONTRAST
            };
            let num = clean_f32_to_f64(clamped);
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "minimum_contrast",
                EditValue::from(num),
            );
        }
        ConfigPatch::ScrollbackMaxBytes(val) => {
            let clamped = val.min(MAX_SCROLLBACK_MAX_BYTES) as i64;
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "scrollback_max_bytes",
                EditValue::from(clamped),
            );
        }
        ConfigPatch::Shell(val) => {
            let s = val
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            set_table_value_preserving_decor(doc.as_table_mut(), "shell", EditValue::from(s));
        }
        ConfigPatch::ConfirmCloseTab(mode) => {
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "confirm_close_tab",
                EditValue::from(mode.as_str()),
            );
        }
        ConfigPatch::PowerSavingMode(mode) => {
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "power_saving_mode",
                EditValue::from(mode.as_str()),
            );
        }
        ConfigPatch::CursorStyle(style) => {
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "cursor_style",
                EditValue::from(style.as_str()),
            );
        }
        ConfigPatch::CursorBlink(mode) => {
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "cursor_blink",
                EditValue::from(mode.as_str()),
            );
        }
        ConfigPatch::SmoothScroll(enabled) => {
            set_table_value_preserving_decor(
                doc.as_table_mut(),
                "smooth_scroll",
                EditValue::from(enabled),
            );
        }
        ConfigPatch::HistoryEnabled(enabled) => {
            set_section_value_preserving_decor(doc, "history", "enabled", EditValue::from(enabled));
        }
        ConfigPatch::HistoryEncryptScrollback(enabled) => {
            set_section_value_preserving_decor(
                doc,
                "history",
                "encrypt_scrollback",
                EditValue::from(enabled),
            );
        }
        ConfigPatch::HistoryScreenMaxLines(lines) => {
            let clamped = lines.min(MAX_HISTORY_SCREEN_MAX_LINES) as i64;
            set_section_value_preserving_decor(
                doc,
                "history",
                "screen_max_lines",
                EditValue::from(clamped),
            );
        }
        ConfigPatch::HistoryShellMaxEntries(entries) => {
            let clamped = entries.min(MAX_HISTORY_SHELL_MAX_ENTRIES) as i64;
            set_section_value_preserving_decor(
                doc,
                "history",
                "shell_max_entries",
                EditValue::from(clamped),
            );
        }
        ConfigPatch::AgentNotificationPolicy(policy) => {
            set_section_value_preserving_decor(
                doc,
                "notifications",
                "agent_policy",
                EditValue::from(policy.as_str()),
            );
        }
        ConfigPatch::TaskNotificationPolicy(policy) => {
            set_section_value_preserving_decor(
                doc,
                "notifications",
                "task_policy",
                EditValue::from(policy.as_str()),
            );
        }
        ConfigPatch::IncludePromptSummary(include) => {
            set_section_value_preserving_decor(
                doc,
                "notifications",
                "include_prompt_summary",
                EditValue::from(include),
            );
        }
        ConfigPatch::TaskDetectionEnabled(enabled) => {
            set_section_value_preserving_decor(doc, "tasks", "enabled", EditValue::from(enabled));
        }
        ConfigPatch::TaskFamilyEnabled(family, enabled) => {
            set_section_value_preserving_decor(
                doc,
                "tasks",
                family.as_str(),
                EditValue::from(enabled),
            );
        }
        ConfigPatch::SearchUrlTemplate(tpl) => {
            set_section_value_preserving_decor(
                doc,
                "content",
                "search_url_template",
                EditValue::from(tpl.trim()),
            );
        }
        ConfigPatch::UrlClickMode(mode) => {
            set_section_value_preserving_decor(
                doc,
                "content",
                "url_click_mode",
                EditValue::from(mode.as_str()),
            );
        }
        ConfigPatch::RemoteEnabled(enabled) => {
            set_section_value_preserving_decor(doc, "remote", "enabled", EditValue::from(enabled));
        }
        ConfigPatch::RemotePassword(password) => {
            set_section_value_preserving_decor(
                doc,
                "remote",
                "password",
                EditValue::from(password),
            );
        }
        ConfigPatch::RemotePort(port) => {
            set_section_value_preserving_decor(
                doc,
                "remote",
                "port",
                EditValue::from(i64::from(port.max(1))),
            );
        }
        ConfigPatch::RemoteLocalEcho(enabled) => {
            set_section_value_preserving_decor(
                doc,
                "remote",
                "local_echo",
                EditValue::from(enabled),
            );
        }
        ConfigPatch::Keybinding(action, binding) => {
            let formatted = KeyBinding::format_toml_opt(binding);
            set_section_value_preserving_decor(
                doc,
                "keybindings",
                action.toml_key(),
                EditValue::from(formatted),
            );
        }
        ConfigPatch::ResetAllKeybindings => {
            let defaults = KeybindingsConfig::default();
            for action in KeyActionId::ALL {
                let formatted = KeyBinding::format_toml_opt(defaults.get(action));
                set_section_value_preserving_decor(
                    doc,
                    "keybindings",
                    action.toml_key(),
                    EditValue::from(formatted),
                );
            }
        }
        ConfigPatch::SshHosts(hosts) => {
            if hosts.is_empty() {
                doc.as_table_mut().remove("ssh_hosts");
            } else {
                let mut arr = ArrayOfTables::new();
                for host in hosts {
                    let mut tbl = Table::new();
                    tbl.insert("title", toml_edit::value(host.title));
                    tbl.insert("command", toml_edit::value(host.command));
                    arr.push(tbl);
                }
                doc["ssh_hosts"] = Item::ArrayOfTables(arr);
            }
        }
    }
}

fn clean_f32_to_f64(v: f32) -> f64 {
    if !v.is_finite() {
        return f64::from(v);
    }
    v.to_string().parse::<f64>().unwrap_or_else(|_| f64::from(v))
}

fn set_table_value_preserving_decor(table: &mut Table, key: &str, mut new_val: EditValue) {
    if let Some(item) = table.get_mut(key) {
        if let Some(old_val) = item.as_value() {
            *new_val.decor_mut() = old_val.decor().clone();
        }
        *item = Item::Value(new_val);
    } else {
        table.insert(key, toml_edit::value(new_val));
    }
}

fn set_inline_value_preserving_decor(
    table: &mut InlineTable,
    key: &str,
    mut new_val: EditValue,
) {
    if let Some(old_val) = table.get_mut(key) {
        *new_val.decor_mut() = old_val.decor().clone();
        *old_val = new_val;
    } else {
        table.insert(key, new_val);
    }
}

fn doc_has_non_empty_remote_password(doc: &DocumentMut) -> bool {
    doc.get("remote")
        .and_then(|item| item.as_table_like())
        .and_then(|tbl| tbl.get("password"))
        .and_then(|pw| pw.as_str())
        .is_some_and(|s| !s.is_empty())
}

fn create_unique_temp_file(
    parent: &Path,
    file_name: &str,
    restrict_mode: bool,
) -> io::Result<(PathBuf, fs::File)> {
    #[cfg(not(unix))]
    let _ = restrict_mode;

    let pid = std::process::id();
    for attempt in 0u32..32 {
        let mut rand_bytes = [0u8; 8];
        if getrandom::fill(&mut rand_bytes).is_err() {
            rand_bytes = (u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes();
        }
        let suffix = u64::from_le_bytes(rand_bytes);
        let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{suffix:016x}"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if restrict_mode {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        match opts.open(&tmp_path) {
            Ok(file) => return Ok((tmp_path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique temporary config file",
    ))
}
