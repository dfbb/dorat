use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use toml::Value as TomlValue;
use toml_edit::{DocumentMut, InlineTable, Item, Table, Value as EditValue};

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub theme: String,
    pub font_family: String,
    pub font_size: f32,
    pub opacity: f32,
    pub scrollback_max_bytes: usize,
    pub shell: Option<String>,
    pub remote: RemoteConfig,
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
            remote: RemoteConfig::default(),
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

#[derive(Debug, Clone, PartialEq)]
pub enum ConfigPatch {
    Theme(String),
    FontFamily(String),
    FontSize(f32),
    Opacity(f32),
    RemoteEnabled(bool),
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
                    message: format!("TOML syntax error: {e}"),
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
                Some(v) if v.is_finite() && (f64::from(MIN_FONT_SIZE)..=f64::from(MAX_FONT_SIZE)).contains(&v) => {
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
                Some(v) if v.is_finite() && (f64::from(MIN_OPACITY)..=f64::from(MAX_OPACITY)).contains(&v) => {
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
            "remote" => match val.as_table() {
                Some(remote_table) => {
                    parse_remote_lenient(remote_table, &mut cfg.remote, &mut warnings);
                }
                None => push_warn(&mut warnings, "remote", "expected a [remote] table"),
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
/// and formatting:
/// - If `path` exists with a TOML syntax error, returns `Err(ConfigWriteError::SyntaxError(_))`
///   and NEVER modifies the file.
/// - If `path` does not exist, creates parent directories and atomically creates the file.
/// - Writes via a same-directory temporary file + atomic `rename`.
/// - On Unix, enforces `0o600` permissions whenever the resulting `remote.password` is non-empty.
pub fn update_config_in_place(path: &Path, patch: ConfigPatch) -> Result<(), ConfigWriteError> {
    #[cfg(unix)]
    let existing_mode: Option<u32> = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o777)
    };

    let mut doc = match fs::read_to_string(path) {
        Ok(existing) => existing
            .parse::<DocumentMut>()
            .map_err(|e| ConfigWriteError::SyntaxError(e.to_string()))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => DocumentMut::new(),
        Err(e) => return Err(ConfigWriteError::Io(e)),
    };

    apply_patch(&mut doc, patch);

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
        ConfigPatch::RemoteEnabled(enabled) => {
            let root = doc.as_table_mut();
            if let Some(item) = root.get_mut("remote") {
                if let Some(tbl) = item.as_table_mut() {
                    set_table_value_preserving_decor(tbl, "enabled", EditValue::from(enabled));
                    return;
                }
                if let Some(inline) = item.as_inline_table_mut() {
                    set_inline_value_preserving_decor(inline, "enabled", EditValue::from(enabled));
                    return;
                }
            }
            let mut remote_tbl = Table::new();
            remote_tbl.insert("enabled", toml_edit::value(enabled));
            root.insert("remote", Item::Table(remote_tbl));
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
