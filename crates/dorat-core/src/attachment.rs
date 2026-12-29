use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::write::ZlibEncoder;
use flate2::{Compression, Crc};

use crate::history_format::generate_tab_uuid_v4;

/// Default and maximum allowed size in bytes for a single image attachment (10 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
/// Alias for `MAX_ATTACHMENT_BYTES`.
pub const DEFAULT_MAX_ATTACHMENT_BYTES: usize = MAX_ATTACHMENT_BYTES;
/// Maximum allowed raw uncompressed clipboard buffer size (e.g. 32bpp Win32 DIB) (64 MiB).
pub const MAX_CLIPBOARD_RAW_BYTES: usize = 64 * 1024 * 1024;
/// Maximum allowed width or height in pixels for encoded/decoded images.
pub const MAX_IMAGE_DIMENSION: u32 = 16_384;
/// Maximum number of dropped files accepted in a single batch.
pub const MAX_DROP_BATCH_FILES: usize = 16;
/// Maximum cumulative bytes accepted across a single attachment upload batch (64 MiB).
/// Strictly below `ATTACHMENT_DIR_MAX_BYTES` (100 MiB) so an in-flight batch can never evict
/// its own earlier uploaded files during directory budget pruning.
pub const MAX_ATTACHMENT_BATCH_BYTES: usize = 64 * 1024 * 1024;
/// Time-to-live for persisted paste attachments before automatic pruning (24 hours).
pub const ATTACHMENT_TTL_SECS: u64 = 24 * 60 * 60;
/// Total disk budget for persisted `paste-*` attachments in the paste directory (100 MiB).
pub const ATTACHMENT_DIR_MAX_BYTES: u64 = 100 * 1024 * 1024;
/// Default subdirectory name inside the OS temp directory for persisted paste attachments.
pub const PASTE_DIR_NAME: &str = "dorat-paste";

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    #[error("attachment payload is empty")]
    Empty,
    #[error("attachment payload ({len} bytes) exceeds maximum ({max} bytes)")]
    TooLarge { len: usize, max: usize },
    #[error("unsupported attachment format (expected PNG, JPEG, WebP, or GIF)")]
    UnsupportedFormat,
    #[error("invalid image dimensions: {width}x{height}")]
    InvalidImageDimensions { width: u32, height: u32 },
    #[error("pixel buffer length mismatch: expected {expected} bytes, got {actual}")]
    InvalidPixelBuffer { expected: usize, actual: usize },
    #[error("invalid Windows DIB image: {0}")]
    InvalidDib(String),
    #[error("PNG encoding failed: {0}")]
    PngEncode(String),
    #[error("path cannot be safely escaped for target shell ({reason}): {path}")]
    UnsafeShellPath { path: String, reason: String },
    #[error("attachment I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Target host OS shell family for path escaping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellOs {
    Posix,
    Windows,
}

/// Concrete shell syntax family used for shell-accurate path escaping (P2-6 & P2-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellFlavor {
    /// POSIX `sh` / `bash` / `zsh` / `dash` / `ksh` (`'...'` + `$'...'` for controls).
    Posix,
    /// `fish` shell (`'...'` escaping `\` and `'`; control bytes outside quotes as `\xHH`).
    Fish,
    /// Windows PowerShell (`powershell.exe` / `pwsh.exe`): `'...'` doubling ASCII `'` and
    /// PowerShell Unicode smart single quotes (`U+2018`..=`U+201B`).
    PowerShell,
    /// Windows Command Prompt (`cmd.exe`): `"..."`; rejects `%`, `!`, `"`, and control chars.
    Cmd,
}

impl ShellFlavor {
    pub const fn default_for_os(os: ShellOs) -> Self {
        match os {
            ShellOs::Posix => Self::Posix,
            ShellOs::Windows => Self::PowerShell,
        }
    }

    /// Detects an explicit known shell executable or process name (returning `None` for
    /// non-shell foreground programs such as `claude`, `codex`, `cargo`, or `nvim`).
    pub fn detect_explicit(shell_spec: &str) -> Option<Self> {
        let trimmed = shell_spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Extract argv[0] from command specs like `"C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo`
        // or `/opt/homebrew/bin/fish -l` or `C:\Windows\System32\cmd.exe /K ...`.
        let exe_part = if let Some(after_quote) = trimmed.strip_prefix('"') {
            after_quote.split('"').next().unwrap_or(after_quote)
        } else if let Some(idx) = trimmed.to_ascii_lowercase().find(".exe") {
            &trimmed[..idx + 4]
        } else {
            trimmed.split_whitespace().next().unwrap_or(trimmed)
        };
        let basename = exe_part.rsplit(['/', '\\']).next().unwrap_or(exe_part);
        let basename = basename.strip_prefix('-').unwrap_or(basename);
        let lower = basename.to_ascii_lowercase();
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        match stem {
            "fish" => Some(Self::Fish),
            "cmd" | "command" => Some(Self::Cmd),
            "pwsh" | "pwsh-preview" | "powershell" => Some(Self::PowerShell),
            "sh" | "bash" | "rbash" | "zsh" | "dash" | "ksh" | "mksh" | "ash" | "tcsh" | "csh" => {
                Some(Self::Posix)
            }
            _ => None,
        }
    }

    /// Resolves the effective `ShellFlavor` for a tab by checking (in priority order):
    /// 1. Live foreground process name (if it is itself an explicit shell, e.g. nested `fish` or `cmd`),
    /// 2. The tab's spawned `shell_exe`,
    /// 3. Configured/environment fallback shell,
    /// 4. OS default (`Posix` on Unix, `PowerShell` on Windows).
    pub fn resolve_for_tab(
        foreground_process: Option<&str>,
        tab_shell: Option<&str>,
        fallback_shell: Option<&str>,
        fallback_os: ShellOs,
    ) -> Self {
        foreground_process
            .and_then(Self::detect_explicit)
            .or_else(|| tab_shell.and_then(Self::detect_explicit))
            .or_else(|| fallback_shell.and_then(Self::detect_explicit))
            .unwrap_or_else(|| Self::default_for_os(fallback_os))
    }
}

impl ShellOs {
    /// Returns the shell family matching the local compile target.
    pub const fn current() -> Self {
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(not(windows))]
        {
            Self::Posix
        }
    }

    /// Maps `ServerControl::Welcome.server_os` (e.g. `"windows"`, `"macos"`, `"linux"`)
    /// to the corresponding shell family, falling back to `ShellOs::current()` when absent.
    pub fn from_server_os(os: Option<&str>) -> Self {
        match os {
            Some(s) if s.eq_ignore_ascii_case("windows") => Self::Windows,
            Some(_) => Self::Posix,
            None => Self::current(),
        }
    }
}

fn is_posix_safe_unquoted_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b':' | b'@' | b'+' | b'-')
}

fn is_windows_safe_unquoted_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'\\' | b':' | b'/' | b'-')
}

/// Escapes a filesystem path for POSIX Bourne-compatible shells (`sh`/`bash`/`zsh`/`dash`/`ksh`).
///
/// - Strips NUL bytes so they never reach the PTY.
/// - Safe ASCII paths (`[A-Za-z0-9_./:@+-]`) are returned unquoted.
/// - Paths containing ASCII control characters use ANSI-C quoting `$'...'` so zero raw
///   control bytes (such as `\r`, `\n`, or `\x1b`) can reach the PTY.
/// - All other paths use single quotes `'...'` with embedded `'` escaped as `'\''`.
pub fn escape_path_for_posix_shell(raw: &str) -> String {
    let cleaned_owned;
    let s: &str = if raw.contains('\0') {
        cleaned_owned = raw.replace('\0', "");
        &cleaned_owned
    } else {
        raw
    };

    if s.is_empty() {
        return "''".to_string();
    }

    if s.bytes().all(is_posix_safe_unquoted_byte) {
        return s.to_string();
    }

    if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        let mut out = String::with_capacity(s.len() + 8);
        out.push_str("$'");
        for ch in s.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                '\r' => out.push_str("\\r"),
                '\n' => out.push_str("\\n"),
                '\t' => out.push_str("\\t"),
                '\x1b' => out.push_str("\\e"),
                c if (c as u32) < 0x20 || c == '\x7f' => {
                    use std::fmt::Write as _;
                    let _ = write!(out, "\\x{:02x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push('\'');
        return out;
    }

    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Escapes text or a local path for `PasteEscaped`:
/// - Strips NUL bytes so they never reach the PTY.
/// - Items containing ASCII control chars (`< 0x20` or `0x7f`, incl. CR/LF) reuse `$'...'`
///   quoting from [`escape_path_for_posix_shell`] so zero raw `\r`/`\n` reach the PTY.
/// - Ordinary ASCII outside the POSIX safe set `[A-Za-z0-9_./:@+-]` gets backslash-escaped;
///   non-ASCII characters pass through unchanged.
pub fn escape_for_paste_escaped(raw: &str) -> String {
    let cleaned_owned;
    let s: &str = if raw.contains('\0') {
        cleaned_owned = raw.replace('\0', "");
        &cleaned_owned
    } else {
        raw
    };
    if s.is_empty() {
        return String::new();
    }
    if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return escape_path_for_posix_shell(s);
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii() && !is_posix_safe_unquoted_byte(ch as u8) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Escapes each local path independently for `PasteEscaped` and joins them with spaces.
pub fn join_paste_escaped_paths(paths: &[std::path::PathBuf]) -> String {
    paths
        .iter()
        .map(|p| escape_for_paste_escaped(&p.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Escapes a filesystem path for the `fish` shell (P2-7).
///
/// Unlike POSIX Bourne shells, `fish` interprets `\\` and `\'` as escape sequences inside single
/// quotes and does NOT support `$'...'`. This escaper escapes both `\` and `'` inside `'...'` and
/// emits ASCII control characters outside quotes using `\xHH` concatenation.
pub fn escape_path_for_fish(raw: &str) -> String {
    let cleaned_owned;
    let s: &str = if raw.contains('\0') {
        cleaned_owned = raw.replace('\0', "");
        &cleaned_owned
    } else {
        raw
    };

    if s.is_empty() {
        return "''".to_string();
    }

    if s.bytes().all(is_posix_safe_unquoted_byte) {
        return s.to_string();
    }

    let mut out = String::with_capacity(s.len() + 4);
    let mut in_single_quote = false;
    for ch in s.chars() {
        let code = ch as u32;
        if code < 0x20 || code == 0x7f {
            if in_single_quote {
                out.push('\'');
                in_single_quote = false;
            }
            use std::fmt::Write as _;
            let _ = write!(out, "\\x{code:02x}");
        } else {
            if !in_single_quote {
                out.push('\'');
                in_single_quote = true;
            }
            match ch {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                c => out.push(c),
            }
        }
    }
    if in_single_quote {
        out.push('\'');
    }
    out
}

fn is_powershell_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

/// Escapes a filesystem path for PowerShell (`powershell.exe` / `pwsh.exe`) (P2-6).
///
/// - Strips NUL and ASCII control characters (`< 0x20`, `0x7F`).
/// - Safe ASCII paths (`[A-Za-z0-9_.\:/-]`) are returned unquoted.
/// - All other paths use PowerShell single quotes `'...'`, doubling ASCII `'` AND all PowerShell
///   Unicode smart single-quote delimiters (`U+2018`..=`U+201B`). Inside PowerShell single
///   quotes, `$`, backticks, `"`, `%VAR%`, `&`, `|`, `;`, trailing `\`, and Unicode smart double
///   quotes (`U+201C`..=`U+201E`) are strictly literal.
pub fn escape_path_for_powershell(raw: &str) -> String {
    let cleaned_owned;
    let s: &str = if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        cleaned_owned = raw
            .chars()
            .filter(|&c| {
                let code = c as u32;
                code >= 0x20 && code != 0x7f
            })
            .collect::<String>();
        &cleaned_owned
    } else {
        raw
    };

    if s.is_empty() {
        return "''".to_string();
    }

    if s.bytes().all(is_windows_safe_unquoted_byte) {
        return s.to_string();
    }

    let mut out = String::with_capacity(s.len() + 4);
    out.push('\'');
    for ch in s.chars() {
        if is_powershell_single_quote(ch) {
            out.push(ch);
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Escapes a filesystem path for Windows `cmd.exe` (P2-6).
///
/// - Rejects characters that `cmd.exe` cannot represent safely inside double quotes without
///   environment expansion or quote breakout: `%` (`%VAR%` expands inside `"..."`), `!`
///   (delayed expansion under `cmd /V:ON`), `"` (terminates `"..."` quote toggle), and ASCII
///   control characters (`< 0x20`, `0x7F`).
/// - Safe ASCII paths (`[A-Za-z0-9_.\:/-]`) are returned unquoted.
/// - All other paths (including spaces, `&`, `|`, `^`, `(`, `)`, `$`, `'`, Unicode) are wrapped
///   in `"..."` with trailing-backslash protection so the closing quote is never escaped.
pub fn escape_path_for_cmd(raw: &str) -> Result<String, AttachmentError> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(AttachmentError::UnsafeShellPath {
            path: raw.to_string(),
            reason: "control characters cannot be safely quoted in cmd.exe".to_string(),
        });
    }
    if raw.is_empty() {
        return Ok("\"\"".to_string());
    }
    if raw.contains('%') {
        return Err(AttachmentError::UnsafeShellPath {
            path: raw.to_string(),
            reason: "'%' triggers environment variable expansion inside quotes in cmd.exe"
                .to_string(),
        });
    }
    if raw.contains('!') {
        return Err(AttachmentError::UnsafeShellPath {
            path: raw.to_string(),
            reason: "'!' triggers delayed expansion inside quotes in cmd.exe".to_string(),
        });
    }
    if raw.contains('"') {
        return Err(AttachmentError::UnsafeShellPath {
            path: raw.to_string(),
            reason: "'\"' breaks out of double quotes in cmd.exe".to_string(),
        });
    }
    if raw.bytes().all(is_windows_safe_unquoted_byte) {
        return Ok(raw.to_string());
    }

    let trimmed = raw.trim_end_matches('\\');
    let mut out = String::with_capacity(raw.len() + 4);
    out.push('"');
    if !trimmed.is_empty() && !trimmed.ends_with(':') {
        out.push_str(trimmed);
    } else {
        let trailing_bs = raw.len() - trimmed.len();
        out.push_str(trimmed);
        for _ in 0..(trailing_bs * 2) {
            out.push('\\');
        }
    }
    out.push('"');
    Ok(out)
}

/// Escapes a filesystem path for Windows PowerShell (legacy OS-only wrapper).
///
/// Prefer [`escape_path_for_flavor`] with the tab's resolved [`ShellFlavor`] so `cmd.exe` and
/// PowerShell use distinct quoting rules.
pub fn escape_path_for_windows_shell(raw: &str) -> String {
    escape_path_for_powershell(raw)
}

/// Escapes `raw` for the specified concrete [`ShellFlavor`].
pub fn escape_path_for_flavor(raw: &str, flavor: ShellFlavor) -> Result<String, AttachmentError> {
    match flavor {
        ShellFlavor::Posix => Ok(escape_path_for_posix_shell(raw)),
        ShellFlavor::Fish => Ok(escape_path_for_fish(raw)),
        ShellFlavor::PowerShell => Ok(escape_path_for_powershell(raw)),
        ShellFlavor::Cmd => escape_path_for_cmd(raw),
    }
}

/// Escapes each path for `flavor` and joins them with single ASCII spaces.
pub fn join_escaped_paths_for_flavor(
    paths: &[String],
    flavor: ShellFlavor,
) -> Result<String, AttachmentError> {
    let mut out = String::new();
    for (idx, p) in paths.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(&escape_path_for_flavor(p, flavor)?);
    }
    Ok(out)
}

/// Escapes `raw` for the specified shell OS family (uses default flavor for `os`).
pub fn escape_shell_path(raw: &str, os: ShellOs) -> String {
    match os {
        ShellOs::Posix => escape_path_for_posix_shell(raw),
        ShellOs::Windows => escape_path_for_powershell(raw),
    }
}

/// Escapes each path for `os` and joins them with single ASCII spaces.
pub fn join_escaped_paths(paths: &[String], os: ShellOs) -> String {
    let mut out = String::new();
    for (idx, p) in paths.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(&escape_shell_path(p, os));
    }
    out
}

/// Supported raster image attachment formats validated by magic bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
}

impl ImageFormat {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Gif => "gif",
        }
    }

    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
        }
    }
}

/// Detects a supported raster image format strictly from its leading magic bytes.
///
/// Explicitly rejects SVG, HTML, BMP, TIFF, truncated headers, and arbitrary binaries.
pub fn detect_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.len() >= 8 && bytes[0..8] == PNG_SIGNATURE {
        return Some(ImageFormat::Png);
    }
    if bytes.len() >= 3 && bytes[0..3] == [0xFF, 0xD8, 0xFF] {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(ImageFormat::Webp);
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Some(ImageFormat::Gif);
    }
    None
}

/// Case-insensitive file extension pre-check for supported image formats.
/// Callers MUST still validate file contents via `detect_image_format` after reading.
pub fn is_supported_image_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    ext.eq_ignore_ascii_case("png")
        || ext.eq_ignore_ascii_case("jpg")
        || ext.eq_ignore_ascii_case("jpeg")
        || ext.eq_ignore_ascii_case("webp")
        || ext.eq_ignore_ascii_case("gif")
}

fn write_png_chunk(
    out: &mut Vec<u8>,
    chunk_type: &[u8; 4],
    data: &[u8],
) -> Result<(), AttachmentError> {
    let len = u32::try_from(data.len())
        .map_err(|_| AttachmentError::PngEncode("PNG chunk length overflows u32".to_string()))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc = Crc::new();
    crc.update(chunk_type);
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
    Ok(())
}

/// Encodes an 8-bit RGBA pixel buffer (`width * height * 4` bytes) into a standard PNG byte stream
/// using zero extra dependencies (`flate2::write::ZlibEncoder` + `flate2::Crc`).
pub fn encode_rgba_to_png(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Vec<u8>, AttachmentError> {
    if width == 0 || height == 0 || width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(AttachmentError::InvalidImageDimensions { width, height });
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(AttachmentError::InvalidImageDimensions { width, height })?;
    if rgba.len() != expected {
        return Err(AttachmentError::InvalidPixelBuffer {
            expected,
            actual: rgba.len(),
        });
    }

    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    let row_bytes = (width as usize) * 4;
    for row in rgba.chunks_exact(row_bytes) {
        enc.write_all(&[0u8])
            .map_err(|e| AttachmentError::PngEncode(e.to_string()))?;
        enc.write_all(row)
            .map_err(|e| AttachmentError::PngEncode(e.to_string()))?;
    }
    let compressed = enc
        .finish()
        .map_err(|e| AttachmentError::PngEncode(e.to_string()))?;

    let mut out = Vec::with_capacity(8 + 25 + 12 + compressed.len() + 12);
    out.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth: 8
    ihdr[9] = 6; // color type: RGBA
    ihdr[10] = 0; // compression: deflate
    ihdr[11] = 0; // filter: adaptive (none per row)
    ihdr[12] = 0; // interlace: none
    write_png_chunk(&mut out, b"IHDR", &ihdr)?;
    write_png_chunk(&mut out, b"IDAT", &compressed)?;
    write_png_chunk(&mut out, b"IEND", &[])?;

    if out.len() > MAX_ATTACHMENT_BYTES {
        return Err(AttachmentError::TooLarge {
            len: out.len(),
            max: MAX_ATTACHMENT_BYTES,
        });
    }

    Ok(out)
}

/// Encodes an 8-bit BGRA pixel buffer (`width * height * 4` bytes) into a standard RGBA PNG.
pub fn encode_bgra_to_png(
    width: u32,
    height: u32,
    bgra: &[u8],
) -> Result<Vec<u8>, AttachmentError> {
    if width == 0 || height == 0 || width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(AttachmentError::InvalidImageDimensions { width, height });
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(AttachmentError::InvalidImageDimensions { width, height })?;
    if bgra.len() != expected {
        return Err(AttachmentError::InvalidPixelBuffer {
            expected,
            actual: bgra.len(),
        });
    }
    let mut rgba = Vec::with_capacity(expected);
    for px in bgra.as_chunks::<4>().0 {
        rgba.push(px[2]);
        rgba.push(px[1]);
        rgba.push(px[0]);
        rgba.push(px[3]);
    }
    encode_rgba_to_png(width, height, &rgba)
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, AttachmentError> {
    let slice = buf
        .get(off..off + 2)
        .ok_or_else(|| AttachmentError::InvalidDib("truncated DIB header (u16)".to_string()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, AttachmentError> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| AttachmentError::InvalidDib("truncated DIB header (u32)".to_string()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32_le(buf: &[u8], off: usize) -> Result<i32, AttachmentError> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| AttachmentError::InvalidDib("truncated DIB header (i32)".to_string()))?;
    Ok(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn extract_bitfield_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    if max_val == 0 {
        return 0;
    }
    let val = (pixel & mask) >> shift;
    if max_val == 0xFF {
        val as u8
    } else {
        ((u64::from(val) * 255) / u64::from(max_val)) as u8
    }
}

/// Decodes a Windows `CF_DIB` / `CF_DIBV5` clipboard memory block into `(width, height, rgba)`.
///
/// Supports `BITMAPINFOHEADER` (`40B`), `BITMAPV4HEADER` (`108B`), `BITMAPV5HEADER` (`124B`),
/// 24-bit and 32-bit pixels, `BI_RGB (0)` and `BI_BITFIELDS (3)`, bottom-up (`biHeight > 0`)
/// and top-down (`biHeight < 0`). All-zero-alpha 32bpp GDI bitmaps are normalized to opaque `255`,
/// while bitmaps containing any non-zero alpha pixel preserve their original alpha channel.
pub fn decode_dib_to_rgba(dib: &[u8]) -> Result<(u32, u32, Vec<u8>), AttachmentError> {
    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;

    if dib.len() < 40 {
        return Err(AttachmentError::InvalidDib(
            "DIB buffer shorter than 40-byte BITMAPINFOHEADER".to_string(),
        ));
    }
    if dib.len() > MAX_CLIPBOARD_RAW_BYTES {
        return Err(AttachmentError::TooLarge {
            len: dib.len(),
            max: MAX_CLIPBOARD_RAW_BYTES,
        });
    }

    let bi_size = read_u32_le(dib, 0)? as usize;
    if bi_size < 40 || bi_size > dib.len() {
        return Err(AttachmentError::InvalidDib(format!(
            "invalid biSize {bi_size} for buffer length {}",
            dib.len()
        )));
    }

    let bi_width = read_i32_le(dib, 4)?;
    let bi_height = read_i32_le(dib, 8)?;
    let bi_planes = read_u16_le(dib, 12)?;
    let bi_bit_count = read_u16_le(dib, 14)?;
    let bi_compression = read_u32_le(dib, 16)?;
    let bi_clr_used = read_u32_le(dib, 32)? as usize;

    if bi_width <= 0 || bi_height == 0 {
        return Err(AttachmentError::InvalidDib(format!(
            "invalid DIB dimensions {bi_width}x{bi_height}"
        )));
    }
    let width = bi_width as u32;
    let top_down = bi_height < 0;
    let height = bi_height.unsigned_abs();
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(AttachmentError::InvalidImageDimensions { width, height });
    }
    if bi_planes != 1 {
        return Err(AttachmentError::InvalidDib(format!(
            "unsupported biPlanes: {bi_planes}"
        )));
    }
    if bi_bit_count != 24 && bi_bit_count != 32 {
        return Err(AttachmentError::InvalidDib(format!(
            "unsupported biBitCount: {bi_bit_count}"
        )));
    }
    if bi_compression != BI_RGB && bi_compression != BI_BITFIELDS {
        return Err(AttachmentError::InvalidDib(format!(
            "unsupported biCompression: {bi_compression}"
        )));
    }
    if bi_compression == BI_BITFIELDS && bi_bit_count != 32 {
        return Err(AttachmentError::InvalidDib(
            "BI_BITFIELDS is only supported for 32bpp DIBs".to_string(),
        ));
    }

    let color_table_bytes = bi_clr_used
        .checked_mul(4)
        .ok_or_else(|| AttachmentError::InvalidDib("color table size overflow".to_string()))?;

    let (r_mask, g_mask, b_mask, a_mask, pixel_offset) = if bi_compression == BI_BITFIELDS {
        if bi_size == 40 {
            if dib.len() < 52 {
                return Err(AttachmentError::InvalidDib(
                    "truncated BI_BITFIELDS mask table".to_string(),
                ));
            }
            let rm = read_u32_le(dib, 40)?;
            let gm = read_u32_le(dib, 44)?;
            let bm = read_u32_le(dib, 48)?;
            let off = 52usize
                .checked_add(color_table_bytes)
                .ok_or_else(|| AttachmentError::InvalidDib("pixel offset overflow".to_string()))?;
            (rm, gm, bm, 0u32, off)
        } else if bi_size >= 52 {
            let rm = read_u32_le(dib, 40)?;
            let gm = read_u32_le(dib, 44)?;
            let bm = read_u32_le(dib, 48)?;
            let am = if bi_size >= 56 {
                read_u32_le(dib, 52)?
            } else {
                0u32
            };
            let off = bi_size
                .checked_add(color_table_bytes)
                .ok_or_else(|| AttachmentError::InvalidDib("pixel offset overflow".to_string()))?;
            (rm, gm, bm, am, off)
        } else {
            return Err(AttachmentError::InvalidDib(format!(
                "invalid biSize {bi_size} for BI_BITFIELDS"
            )));
        }
    } else {
        let off = bi_size
            .checked_add(color_table_bytes)
            .ok_or_else(|| AttachmentError::InvalidDib("pixel offset overflow".to_string()))?;
        (0x00FF_0000u32, 0x0000_FF00u32, 0x0000_00FFu32, 0xFF00_0000u32, off)
    };

    let bytes_per_pixel = (bi_bit_count / 8) as usize;
    let raw_row_bytes = (width as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| AttachmentError::InvalidDib("row width overflow".to_string()))?;
    let stride = raw_row_bytes
        .checked_add(3)
        .map(|v| v & !3)
        .ok_or_else(|| AttachmentError::InvalidDib("row stride overflow".to_string()))?;
    let total_pixel_bytes = stride
        .checked_mul(height as usize)
        .ok_or_else(|| AttachmentError::InvalidDib("pixel buffer overflow".to_string()))?;
    let pixel_end = pixel_offset
        .checked_add(total_pixel_bytes)
        .ok_or_else(|| AttachmentError::InvalidDib("DIB end offset overflow".to_string()))?;
    if pixel_end > dib.len() {
        return Err(AttachmentError::InvalidDib(format!(
            "truncated DIB pixel data: need {pixel_end} bytes, got {}",
            dib.len()
        )));
    }

    let rgba_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(AttachmentError::InvalidImageDimensions { width, height })?;
    let mut rgba = Vec::with_capacity(rgba_len);
    let mut any_nonzero_alpha = false;

    for dst_y in 0..(height as usize) {
        let src_y = if top_down {
            dst_y
        } else {
            (height as usize) - 1 - dst_y
        };
        let row_start = pixel_offset + src_y * stride;
        let src_row = &dib[row_start..row_start + raw_row_bytes];

        if bi_bit_count == 24 {
            for px in src_row.as_chunks::<3>().0 {
                rgba.push(px[2]); // R
                rgba.push(px[1]); // G
                rgba.push(px[0]); // B
                rgba.push(255); // A
            }
        } else if bi_compression == BI_RGB {
            for px in src_row.as_chunks::<4>().0 {
                let a = px[3];
                if a != 0 {
                    any_nonzero_alpha = true;
                }
                rgba.push(px[2]); // R
                rgba.push(px[1]); // G
                rgba.push(px[0]); // B
                rgba.push(a); // A
            }
        } else {
            for px in src_row.as_chunks::<4>().0 {
                let word = u32::from_le_bytes(*px);
                let r = extract_bitfield_channel(word, r_mask);
                let g = extract_bitfield_channel(word, g_mask);
                let b = extract_bitfield_channel(word, b_mask);
                let a = if a_mask != 0 {
                    extract_bitfield_channel(word, a_mask)
                } else {
                    0
                };
                if a != 0 {
                    any_nonzero_alpha = true;
                }
                rgba.push(r);
                rgba.push(g);
                rgba.push(b);
                rgba.push(a);
            }
        }
    }

    if bi_bit_count == 32 && !any_nonzero_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    Ok((width, height, rgba))
}

/// Formats a Unix epoch timestamp (in seconds) as UTC `YYYYMMDD-HHMMSS` using Howard Hinnant's
/// civil-from-days algorithm with zero external date/time dependencies.
pub fn format_utc_timestamp(unix_secs: u64) -> String {
    let days = unix_secs / 86_400;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let z = (days as i64) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Metadata returned after validating and atomically saving an image attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedAttachment {
    pub path: PathBuf,
    pub format: ImageFormat,
    pub len: usize,
}

fn ensure_secure_paste_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "paste attachment directory must not be a symlink",
                ));
            }
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "paste attachment path exists and is not a directory",
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                // SAFETY: `libc::geteuid()` is a pure syscall returning the effective UID.
                let euid = unsafe { libc::geteuid() };
                if meta.uid() != euid {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "paste attachment directory is not owned by the current user",
                    ));
                }
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder.create(dir)?;
                // Re-verify post-creation in case of a concurrent race.
                let meta = fs::symlink_metadata(dir)?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "paste attachment directory failed post-create validation",
                    ));
                }
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                // SAFETY: `libc::geteuid()` is a pure syscall returning the effective UID.
                let euid = unsafe { libc::geteuid() };
                if meta.uid() != euid {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "paste attachment directory is not owned by the current user",
                    ));
                }
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
                Ok(())
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(dir)?;
                Ok(())
            }
        }
        Err(e) => Err(e),
    }
}

fn resolve_default_paste_dir() -> io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let primary = base.join(PASTE_DIR_NAME);
    if ensure_secure_paste_dir(&primary).is_ok() {
        return Ok(primary);
    }

    #[cfg(unix)]
    {
        // SAFETY: `libc::geteuid()` is a pure syscall returning the effective UID.
        let euid = unsafe { libc::geteuid() };
        let fallback = base.join(format!("{PASTE_DIR_NAME}-{euid}"));
        ensure_secure_paste_dir(&fallback)?;
        Ok(fallback)
    }
    #[cfg(not(unix))]
    {
        let fallback = base.join(format!("{PASTE_DIR_NAME}-{}", std::process::id()));
        ensure_secure_paste_dir(&fallback)?;
        Ok(fallback)
    }
}

/// Manages validated temporary paste/upload image attachments with atomic `0600` writes,
/// TTL + disk-budget pruning, and instance-scoped shutdown cleanup.
#[derive(Debug)]
pub struct AttachmentStore {
    dir: PathBuf,
    tracked_files: Mutex<Vec<PathBuf>>,
}

impl AttachmentStore {
    /// Creates an `AttachmentStore` rooted at `dir`, ensuring it exists with `0o700` permissions
    /// and passes symlink/owner verification on Unix.
    pub fn new(dir: PathBuf) -> io::Result<Self> {
        ensure_secure_paste_dir(&dir)?;
        Ok(Self {
            dir,
            tracked_files: Mutex::new(Vec::new()),
        })
    }

    /// Creates an `AttachmentStore` using the default OS temp directory (`<temp_dir>/dorat-paste`,
    /// falling back to `<temp_dir>/dorat-paste-<uid>` if the shared path is unsafe).
    pub fn with_default_dir() -> io::Result<Self> {
        let dir = resolve_default_paste_dir()?;
        Ok(Self {
            dir,
            tracked_files: Mutex::new(Vec::new()),
        })
    }

    /// Returns the root directory of this attachment store.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Validates magic bytes & size, prunes stale/over-budget `paste-*` files, and atomically
    /// writes `bytes` with `0o600` permissions on Unix.
    pub fn save_validated_image(&self, bytes: &[u8]) -> Result<SavedAttachment, AttachmentError> {
        self.save_validated_image_at(bytes, SystemTime::now())
    }

    /// Deterministic-clock variant of `save_validated_image` for testing.
    pub fn save_validated_image_at(
        &self,
        bytes: &[u8],
        now: SystemTime,
    ) -> Result<SavedAttachment, AttachmentError> {
        if bytes.is_empty() {
            return Err(AttachmentError::Empty);
        }
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(AttachmentError::TooLarge {
                len: bytes.len(),
                max: MAX_ATTACHMENT_BYTES,
            });
        }
        let format = detect_image_format(bytes).ok_or(AttachmentError::UnsupportedFormat)?;

        // Re-ensure directory exists and stays secure in case an OS temp cleaner removed it.
        ensure_secure_paste_dir(&self.dir)?;

        // Best-effort pruning before persisting the incoming attachment.
        let _ = self.prune_stale_at(now, bytes.len() as u64);

        let unix_secs = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let ts = format_utc_timestamp(unix_secs);
        let id = generate_tab_uuid_v4();
        let tmp_path = self.dir.join(format!(".tmp-{id}"));
        let final_path = self
            .dir
            .join(format!("paste-{ts}-{id}.{}", format.extension()));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let mut file = opts.open(&tmp_path)?;
        let write_res = (|| -> io::Result<()> {
            file.write_all(bytes)?;
            file.flush()?;
            Ok(())
        })();
        drop(file);

        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(AttachmentError::Io(e));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)) {
                let _ = fs::remove_file(&tmp_path);
                return Err(AttachmentError::Io(e));
            }
        }

        if let Err(e) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(AttachmentError::Io(e));
        }

        if let Ok(mut guard) = self.tracked_files.lock() {
            guard.push(final_path.clone());
        }

        Ok(SavedAttachment {
            path: final_path,
            format,
            len: bytes.len(),
        })
    }

    /// Prunes expired (`> 24h`) and over-budget (`> 100 MiB`) `paste-*` files at the current time.
    pub fn prune_stale(&self) -> io::Result<usize> {
        self.prune_stale_at(SystemTime::now(), 0)
    }

    /// Prunes expired (`> 24h`) and over-budget (`> 100 MiB` including `incoming_bytes`)
    /// `paste-*` regular files in `self.dir`. Never touches non-`paste-*` files, directories,
    /// or symlinks.
    pub fn prune_stale_at(&self, now: SystemTime, incoming_bytes: u64) -> io::Result<usize> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };

        let cutoff = now.checked_sub(Duration::from_secs(ATTACHMENT_TTL_SECS));
        let mut deleted = 0usize;
        let mut survivors: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut total_bytes: u64 = 0;

        for entry_res in entries {
            let Ok(entry) = entry_res else {
                continue;
            };
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            if !name_str.starts_with("paste-") {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }

            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            if let Some(cut) = cutoff
                && mtime < cut
            {
                if fs::remove_file(&path).is_ok() {
                    deleted += 1;
                }
                continue;
            }

            let len = meta.len();
            total_bytes = total_bytes.saturating_add(len);
            survivors.push((mtime, len, path));
        }

        if total_bytes.saturating_add(incoming_bytes) > ATTACHMENT_DIR_MAX_BYTES {
            // Evict oldest `paste-*` files first until total + incoming fits within budget.
            survivors.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
            for (_, len, path) in survivors {
                if total_bytes.saturating_add(incoming_bytes) <= ATTACHMENT_DIR_MAX_BYTES {
                    break;
                }
                if fs::remove_file(&path).is_ok() {
                    deleted += 1;
                    total_bytes = total_bytes.saturating_sub(len);
                }
            }
        }

        Ok(deleted)
    }

    /// Removes only attachment files saved by this `AttachmentStore` instance, and removes
    /// the directory if it becomes empty.
    pub fn cleanup_tracked(&self) {
        let tracked = {
            let mut guard = self
                .tracked_files
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for path in tracked {
            let _ = fs::remove_file(path);
        }
        let _ = fs::remove_dir(&self.dir);
    }
}
