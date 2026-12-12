use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use toml::Value as TomlValue;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value as EditValue};

use crate::keybindings::{KeyActionId, KeyBinding, KeybindingsConfig};

pub const DEFAULT_THEME: &str = "light:Catppuccin Latte,dark:Catppuccin Mocha";
pub const DEFAULT_FONT_SIZE: f32 = 13.0;
pub const MIN_FONT_SIZE: f32 = 6.0;
pub const MAX_FONT_SIZE: f32 = 96.0;
pub const DEFAULT_OPACITY: f32 = 1.0;
pub const MIN_OPACITY: f32 = 0.1;
pub const MAX_OPACITY: f32 = 1.0;
pub const DEFAULT_SCROLLBACK_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_SCROLLBACK_MAX_BYTES: usize = 1024 * 1024 * 1024;
pub const DEFAULT_REMOTE_BIND_ADDR: &str = "127.0.0.1";
pub const DEFAULT_REMOTE_PORT: u16 = 31577;
pub const DEFAULT_TRUSTED_PROXY: &str = "none";

pub const DEFAULT_HISTORY_ENABLED: bool = true;
pub const DEFAULT_HISTORY_SCREEN_MAX_LINES: usize = 5_000;
pub const MAX_HISTORY_SCREEN_MAX_LINES: usize = 100_000;
pub const DEFAULT_HISTORY_SHELL_MAX_ENTRIES: usize = 2_000;
pub const MAX_HISTORY_SHELL_MAX_ENTRIES: usize = 50_000;
pub const SCREEN_HISTORY_BYTES_PER_LINE: usize = 1024;
pub const DEFAULT_SEARCH_URL_TEMPLATE: &str = "https://www.google.com/search?q={query}";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    pub enabled: bool,
    pub screen_max_lines: usize,
    pub shell_max_entries: usize,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_HISTORY_ENABLED,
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

/// Validates a search URL template: must be non-empty, use `http://` or `https://`,
/// contain `{query}`, and contain no whitespace or ASCII control characters.
pub fn is_valid_search_url_template(template: &str) -> bool {
    let trimmed = template.trim();
    if trimmed.is_empty() || !trimmed.contains("{query}") {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return false;
    }
    !trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub theme: String,
    pub font_family: String,
    pub font_size: f32,
    pub opacity: f32,
    pub scrollback_max_bytes: usize,
    pub shell: Option<String>,
    pub history: HistoryConfig,
    pub content: ContentConfig,
    pub remote: RemoteConfig,
    pub keybindings: KeybindingsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: DEFAULT_THEME.to_string(),
            font_family: default_font_family().to_string(),
            font_size: DEFAULT_FONT_SIZE,
            opacity: DEFAULT_OPACITY,
            scrollback_max_bytes: DEFAULT_SCROLLBACK_MAX_BYTES,
            shell: None,
            history: HistoryConfig::default(),
            content: ContentConfig::default(),
            remote: RemoteConfig::default(),
            keybindings: KeybindingsConfig::default(),
        }
    }
}

pub fn default_font_family() -> &'static str {
    if cfg!(target_os = "windows") {
        "Cascadia Mono"
    } else {
        "Menlo"
    }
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

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    pub enabled: bool,
    pub password: String,
    pub bind_addr: String,
    pub port: u16,
    pub trusted_proxy: String,
    pub trusted_proxy_cidrs: Vec<String>,
    pub allow_insecure_http: bool,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            password: String::new(),
            bind_addr: DEFAULT_REMOTE_BIND_ADDR.to_string(),
            port: DEFAULT_REMOTE_PORT,
            trusted_proxy: DEFAULT_TRUSTED_PROXY.to_string(),
            trusted_proxy_cidrs: Vec::new(),
            allow_insecure_http: false,
        }
    }
}

impl fmt::Debug for RemoteConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteConfig")
            .field("enabled", &self.enabled)
            .field("password", &"<redacted>")
            .field("bind_addr", &self.bind_addr)
            .field("port", &self.port)
            .field("trusted_proxy", &self.trusted_proxy)
            .field("trusted_proxy_cidrs", &self.trusted_proxy_cidrs)
            .field("allow_insecure_http", &self.allow_insecure_http)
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
    Theme(String),
    FontFamily(String),
    FontSize(f32),
    Opacity(f32),
    ScrollbackMaxBytes(usize),
    Shell(Option<String>),
    HistoryEnabled(bool),
    HistoryScreenMaxLines(usize),
    HistoryShellMaxEntries(usize),
    SearchUrlTemplate(String),
    UrlClickMode(UrlClickMode),
    RemoteEnabled(bool),
    RemotePassword(String),
    RemoteBindAddr(String),
    RemotePort(u16),
    RemoteTrustedProxy(String),
    RemoteTrustedProxyCidrs(Vec<String>),
    RemoteAllowInsecureHttp(bool),
    Keybinding(KeyActionId, Option<KeyBinding>),
    ResetAllKeybindings,
}

impl fmt::Debug for ConfigPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Theme(v) => f.debug_tuple("Theme").field(v).finish(),
            Self::FontFamily(v) => f.debug_tuple("FontFamily").field(v).finish(),
            Self::FontSize(v) => f.debug_tuple("FontSize").field(v).finish(),
            Self::Opacity(v) => f.debug_tuple("Opacity").field(v).finish(),
            Self::ScrollbackMaxBytes(v) => f.debug_tuple("ScrollbackMaxBytes").field(v).finish(),
            Self::Shell(v) => f.debug_tuple("Shell").field(v).finish(),
            Self::HistoryEnabled(v) => f.debug_tuple("HistoryEnabled").field(v).finish(),
            Self::HistoryScreenMaxLines(v) => {
                f.debug_tuple("HistoryScreenMaxLines").field(v).finish()
            }
            Self::HistoryShellMaxEntries(v) => {
                f.debug_tuple("HistoryShellMaxEntries").field(v).finish()
            }
            Self::SearchUrlTemplate(v) => f.debug_tuple("SearchUrlTemplate").field(v).finish(),
            Self::UrlClickMode(v) => f.debug_tuple("UrlClickMode").field(v).finish(),
            Self::RemoteEnabled(v) => f.debug_tuple("RemoteEnabled").field(v).finish(),
            Self::RemotePassword(_) => f
                .debug_tuple("RemotePassword")
                .field(&"[REDACTED]")
                .finish(),
            Self::RemoteBindAddr(v) => f.debug_tuple("RemoteBindAddr").field(v).finish(),
            Self::RemotePort(v) => f.debug_tuple("RemotePort").field(v).finish(),
            Self::RemoteTrustedProxy(v) => f.debug_tuple("RemoteTrustedProxy").field(v).finish(),
            Self::RemoteTrustedProxyCidrs(v) => {
                f.debug_tuple("RemoteTrustedProxyCidrs").field(v).finish()
            }
            Self::RemoteAllowInsecureHttp(v) => {
                f.debug_tuple("RemoteAllowInsecureHttp").field(v).finish()
            }
            Self::Keybinding(action, binding) => {
                f.debug_tuple("Keybinding").field(action).field(binding).finish()
            }
            Self::ResetAllKeybindings => f.write_str("ResetAllKeybindings"),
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
            "history" => match val.as_table() {
                Some(history_table) => {
                    parse_history_lenient(history_table, &mut cfg.history, &mut warnings);
                }
                None => push_warn(&mut warnings, "history", "expected a [history] table"),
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
    for (key, val) in table {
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
                Ok(parsed) => keybindings.set(action, parsed),
                Err(msg) => push_warn(warnings, format!("keybindings.{key}"), msg),
            },
            None => push_warn(
                warnings,
                format!("keybindings.{key}"),
                "expected a shortcut string",
            ),
        }
    }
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
            "bind_addr" => match val.as_str() {
                Some(s) => {
                    let trimmed = s.trim();
                    if is_valid_bind_addr(trimmed) {
                        remote.bind_addr = trimmed.to_string();
                    } else {
                        push_warn(
                            warnings,
                            "remote.bind_addr",
                            "must be a valid IP address or 'localhost'",
                        );
                    }
                }
                None => push_warn(warnings, "remote.bind_addr", "expected a string"),
            },
            "port" => match val.as_integer() {
                Some(p) if (1..=65535).contains(&p) => remote.port = p as u16,
                Some(_) => push_warn(warnings, "remote.port", "must be an integer in 1..=65535"),
                None => push_warn(warnings, "remote.port", "expected an integer"),
            },
            "trusted_proxy" => match val.as_str() {
                Some(s) => {
                    let trimmed = s.trim();
                    if is_valid_trusted_proxy(trimmed) {
                        remote.trusted_proxy = trimmed.to_ascii_lowercase();
                    } else {
                        push_warn(
                            warnings,
                            "remote.trusted_proxy",
                            "expected 'none', 'cloudflare', or 'xff:<hops>' (hops >= 1)",
                        );
                    }
                }
                None => push_warn(warnings, "remote.trusted_proxy", "expected a string"),
            },
            "trusted_proxy_cidrs" => match val.as_array() {
                Some(arr) => {
                    let mut valid = Vec::with_capacity(arr.len());
                    for item in arr {
                        match item.as_str() {
                            Some(s) => {
                                let trimmed = s.trim();
                                if trimmed.parse::<IpNet>().is_ok() {
                                    valid.push(trimmed.to_string());
                                } else {
                                    push_warn(
                                        warnings,
                                        "remote.trusted_proxy_cidrs",
                                        format!("invalid CIDR entry '{trimmed}' skipped"),
                                    );
                                }
                            }
                            None => push_warn(
                                warnings,
                                "remote.trusted_proxy_cidrs",
                                "non-string CIDR entry skipped",
                            ),
                        }
                    }
                    remote.trusted_proxy_cidrs = valid;
                }
                None => push_warn(
                    warnings,
                    "remote.trusted_proxy_cidrs",
                    "expected an array of CIDR strings",
                ),
            },
            "allow_insecure_http" => match val.as_bool() {
                Some(b) => remote.allow_insecure_http = b,
                None => push_warn(warnings, "remote.allow_insecure_http", "expected a boolean"),
            },
            unknown => push_warn(
                warnings,
                format!("remote.{unknown}"),
                "unknown configuration key (ignored)",
            ),
        }
    }
}

fn is_valid_bind_addr(addr: &str) -> bool {
    !addr.is_empty() && (addr.parse::<IpAddr>().is_ok() || addr.eq_ignore_ascii_case("localhost"))
}

fn is_valid_trusted_proxy(spec: &str) -> bool {
    let lower = spec.to_ascii_lowercase();
    if lower == "none" || lower == "cloudflare" {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("xff:") {
        return rest.parse::<usize>().is_ok_and(|hops| hops >= 1);
    }
    false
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
        "opacity",
        EditValue::from(clean_f32_to_f64(defaults.opacity)),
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

    // [remote]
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
        "bind_addr",
        EditValue::from(defaults.remote.bind_addr.as_str()),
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
        "trusted_proxy",
        EditValue::from(defaults.remote.trusted_proxy.as_str()),
    );
    insert_section_key_if_missing(
        doc,
        "remote",
        "trusted_proxy_cidrs",
        strings_to_edit_array(&defaults.remote.trusted_proxy_cidrs),
    );
    insert_section_key_if_missing(
        doc,
        "remote",
        "allow_insecure_http",
        EditValue::from(defaults.remote.allow_insecure_http),
    );

    // [keybindings] — strictly preserves existing keys (including explicit `""` unbound entries).
    for action in KeyActionId::ALL {
        let val = KeyBinding::format_toml_opt(defaults.keybindings.get(action));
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

fn strings_to_edit_array(items: &[String]) -> EditValue {
    let mut arr = Array::new();
    for s in items {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            arr.push(trimmed);
        }
    }
    EditValue::Array(arr)
}

fn apply_patch(doc: &mut DocumentMut, patch: ConfigPatch) {
    match patch {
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
        ConfigPatch::Opacity(val) => {
            let clamped = if val.is_finite() {
                val.clamp(MIN_OPACITY, MAX_OPACITY)
            } else {
                DEFAULT_OPACITY
            };
            let num = clean_f32_to_f64(clamped);
            set_table_value_preserving_decor(doc.as_table_mut(), "opacity", EditValue::from(num));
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
        ConfigPatch::HistoryEnabled(enabled) => {
            set_section_value_preserving_decor(doc, "history", "enabled", EditValue::from(enabled));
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
        ConfigPatch::RemoteBindAddr(bind_addr) => {
            set_section_value_preserving_decor(
                doc,
                "remote",
                "bind_addr",
                EditValue::from(bind_addr.trim()),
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
        ConfigPatch::RemoteTrustedProxy(proxy) => {
            set_section_value_preserving_decor(
                doc,
                "remote",
                "trusted_proxy",
                EditValue::from(proxy.trim().to_ascii_lowercase()),
            );
        }
        ConfigPatch::RemoteTrustedProxyCidrs(cidrs) => {
            set_section_value_preserving_decor(
                doc,
                "remote",
                "trusted_proxy_cidrs",
                strings_to_edit_array(&cidrs),
            );
        }
        ConfigPatch::RemoteAllowInsecureHttp(allow) => {
            set_section_value_preserving_decor(
                doc,
                "remote",
                "allow_insecure_http",
                EditValue::from(allow),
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
