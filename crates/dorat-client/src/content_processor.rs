//! Zero-scroll-overhead on-demand screen content processor.
//!
//! NEVER invoked during `Terminal::feed()`, `RenderState::update()`, scroll, or
//! frame drawing. Runs strictly on demand for mouse hover, stationary modifier
//! changes, and click release, caching the active logical line by
//! `(tab_id, viewport_gen, logical_start_row, cwd, allow_local_files)` so
//! repeated horizontal cursor motion across the same logical line incurs zero
//! VT FFI calls and zero filesystem `stat()` calls.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use dorat_core::config::is_valid_search_url_template;
use dorat_core::user_home_dir;
use dorat_vt::Terminal;

/// TTL for per-path filesystem existence cache entries used during hover probing.
const PATH_EXISTS_CACHE_TTL: Duration = Duration::from_secs(2);
/// Hard upper bound on cached path existence entries per window cache.
const PATH_EXISTS_CACHE_MAX_ENTRIES: usize = 256;

/// Maximum number of soft-wrapped viewport rows walked when reconstructing a
/// logical line for plain-text URL / file-path scanning.
pub const MAX_SOFT_WRAP_ROWS: usize = 64;

/// Maximum UTF-8 byte length of a selection query passed into search URL templates.
pub const MAX_SEARCH_QUERY_BYTES: usize = 2048;

/// Maximum UTF-8 byte length of a candidate local file path.
pub const MAX_LOCAL_FILE_PATH_BYTES: usize = 1024;

/// Action resolved for a matched screen content span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentAction {
    OpenUrl {
        url: String,
        /// `true` for OSC 8 explicit hyperlinks or plain URLs where every cell
        /// carries ANSI SGR underline styling.
        is_explicit_underline: bool,
    },
    OpenLocalFile {
        path: PathBuf,
        line: Option<u32>,
        col: Option<u32>,
        /// `true` for OSC 8 `file://` hyperlinks or ANSI SGR-underlined file spans.
        is_explicit_underline: bool,
    },
}

impl ContentAction {
    pub const fn is_explicit_underline(&self) -> bool {
        match self {
            Self::OpenUrl {
                is_explicit_underline,
                ..
            }
            | Self::OpenLocalFile {
                is_explicit_underline,
                ..
            } => *is_explicit_underline,
        }
    }
}

/// Context controlling local file-path resolution during on-demand content matching.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalFileContext<'a> {
    /// Active tab working directory (e.g. `TabMeta.cwd` or `Terminal::pwd()`).
    pub cwd: Option<&'a str>,
    /// Strictly `false` for remote sessions so local filesystem probing and opening are disabled.
    pub allow_local_files: bool,
}

/// Half-open column range (`col_start..col_end`) on a single viewport row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellSpan {
    pub row: u16,
    pub col_start: u16,
    pub col_end: u16,
}

impl CellSpan {
    pub const fn contains(self, col: u16, row: u16) -> bool {
        self.row == row && col >= self.col_start && col < self.col_end
    }
}

/// Matched actionable screen content along with all viewport cell spans to highlight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentMatch {
    pub action: ContentAction,
    pub segments: Vec<CellSpan>,
}

#[derive(Debug, Clone)]
struct CachedLogicalLine {
    tab_id: String,
    viewport_gen: u64,
    logical_start_row: u16,
    logical_end_row: u16,
    cwd: Option<String>,
    allow_local_files: bool,
    matches: Vec<ContentMatch>,
}

#[derive(Debug, Clone)]
struct CachedOsc8Span {
    tab_id: String,
    viewport_gen: u64,
    logical_start_row: u16,
    cwd: Option<String>,
    allow_local_files: bool,
    content_match: ContentMatch,
}

/// Single-entry cache keyed by `(tab_id, viewport_gen, logical_start_row, cwd, allow_local_files)`
/// eliminating repeated VT FFI and filesystem `stat()` calls while the pointer moves
/// horizontally along the same logical line.
#[derive(Debug, Default, Clone)]
pub struct LogicalLineCache {
    osc8_hit: Option<CachedOsc8Span>,
    line: Option<CachedLogicalLine>,
    path_exists_cache: HashMap<PathBuf, (Instant, bool)>,
    ffi_reads: u64,
    stat_checks: u64,
}

impl LogicalLineCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.osc8_hit = None;
        self.line = None;
        self.path_exists_cache.clear();
    }

    /// Total VT FFI reads performed through this cache (exposed for cache-hit unit tests).
    pub fn ffi_reads(&self) -> u64 {
        self.ffi_reads
    }

    /// Total local-file existence checks performed through this cache (exposed for cache-hit tests).
    pub fn stat_checks(&self) -> u64 {
        self.stat_checks
    }

    /// Returns the currently cached logical-line key `(tab_id, viewport_gen, logical_start_row)`.
    pub fn cached_key(&self) -> Option<(&str, u64, u16)> {
        self.line
            .as_ref()
            .map(|l| (l.tab_id.as_str(), l.viewport_gen, l.logical_start_row))
            .or_else(|| {
                self.osc8_hit
                    .as_ref()
                    .map(|o| (o.tab_id.as_str(), o.viewport_gen, o.logical_start_row))
            })
    }
}

/// Validates that `url` uses strictly `http://`, `https://`, or `mailto:` and contains
/// no ASCII control characters or whitespace.
pub fn is_safe_external_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    if let Some(rest) = strip_ascii_prefix(trimmed, "https://") {
        return is_valid_http_rest(rest);
    }
    if let Some(rest) = strip_ascii_prefix(trimmed, "http://") {
        return is_valid_http_rest(rest);
    }
    if let Some(rest) = strip_ascii_prefix(trimmed, "mailto:") {
        return is_valid_mailto_rest(rest);
    }
    false
}

/// Builds an external browser search URL from `template` and raw selected `query`:
/// - Strictly validates `template` is `http://` or `https://` containing `{query}`.
/// - Trims `query`, collapses whitespace/newlines to single spaces, truncates safely
///   at `<= 2048` UTF-8 bytes, and applies RFC 3986 percent-encoding.
pub fn build_search_url(template: &str, query: &str) -> Option<String> {
    if !is_valid_search_url_template(template) {
        return None;
    }
    let normalized = normalize_search_query(query);
    if normalized.is_empty() {
        return None;
    }
    let encoded = percent_encode_rfc3986(&normalized);
    let url = template.trim().replace("{query}", &encoded);
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return None;
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    Some(url)
}

/// Strips common compiler/editor location suffixes from a file-path token:
/// - `#L10`, `#L10-L20`, `#L10C5`, `#L10C5-L20C10`
/// - `:42`, `:42:8`, `:42:8-50`
/// - `(42)`, `(42, 8)`
///
/// Preserves Windows drive prefixes like `C:\path` or `C:/path`.
pub fn strip_file_location_suffix(raw: &str) -> (&str, Option<u32>, Option<u32>) {
    // 1. `#L10`, `#L10-L20`, `#L10C5`, `#L10C5-L20C10`
    if let Some(hash_idx) = raw.rfind('#') {
        let base = &raw[..hash_idx];
        let frag = &raw[hash_idx + 1..];
        if !base.is_empty()
            && let Some((line, col)) = parse_hash_line_fragment(frag)
        {
            return (base, Some(line), col);
        }
    }

    // 2. `(42)` or `(42, 8)`
    if let Some(without_close) = raw.strip_suffix(')')
        && let Some(open_idx) = without_close.rfind('(')
    {
        let base = &without_close[..open_idx];
        let inner = without_close[open_idx + 1..].trim();
        if !base.is_empty()
            && let Some((line, col)) = parse_paren_line_col(inner)
        {
            return (base, Some(line), col);
        }
    }

    // 3. `:42` or `:42:8` (or `:42:8-50` / `:42-50`)
    if let Some((base, line, col)) = parse_colon_line_col(raw) {
        return (base, Some(line), col);
    }

    (raw, None, None)
}

fn parse_hash_line_fragment(frag: &str) -> Option<(u32, Option<u32>)> {
    let first = frag.split('-').next()?;
    let rest = first.strip_prefix('L').or_else(|| first.strip_prefix('l'))?;
    if rest.is_empty() {
        return None;
    }
    if let Some(c_idx) = rest.find(['C', 'c']) {
        let line: u32 = rest[..c_idx].parse().ok()?;
        let col: u32 = rest[c_idx + 1..].parse().ok()?;
        Some((line, Some(col)))
    } else {
        let line: u32 = rest.parse().ok()?;
        Some((line, None))
    }
}

fn parse_paren_line_col(inner: &str) -> Option<(u32, Option<u32>)> {
    if let Some((l_str, c_str)) = inner.split_once(',') {
        let line: u32 = l_str.trim().parse().ok()?;
        let col: u32 = c_str.trim().parse().ok()?;
        Some((line, Some(col)))
    } else {
        let line: u32 = inner.parse().ok()?;
        Some((line, None))
    }
}

fn parse_colon_line_col(raw: &str) -> Option<(&str, u32, Option<u32>)> {
    // Strip optional trailing colon (e.g. compiler output `src/foo.rs:42:`).
    let s = raw.strip_suffix(':').unwrap_or(raw);
    let last_colon = s.rfind(':')?;
    // Protect Windows drive letter like `C:`.
    if last_colon <= 1 && s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let last_part = &s[last_colon + 1..];
    let last_num_str = last_part.split('-').next()?;
    let last_num: u32 = last_num_str.parse().ok()?;
    let before_last = &s[..last_colon];
    if before_last.is_empty() {
        return None;
    }

    // Check for `:line:col`
    if let Some(prev_colon) = before_last.rfind(':')
        && !(prev_colon <= 1
            && before_last
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic))
    {
        let mid_part = &before_last[prev_colon + 1..];
        let base = &before_last[..prev_colon];
        if !base.is_empty()
            && !mid_part.is_empty()
            && mid_part.bytes().all(|b| b.is_ascii_digit())
            && let Ok(line) = mid_part.parse::<u32>()
        {
            return Some((base, line, Some(last_num)));
        }
    }

    Some((before_last, last_num, None))
}

fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Returns `true` when `raw` starts with a UNC share, POSIX network (`//`), mixed-slash UNC
/// (`/\`, `\/`), or Win32/NT device namespace prefix (`\\?\`, `\\.\`, `\??\`, `/??/`).
///
/// Checked strictly BEFORE any `std::fs::metadata` or lexical normalization so hovering
/// untrusted terminal output can never trigger outbound SMB/NTLM negotiation or device I/O.
pub fn is_unc_or_device_path_str(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2
        && matches!(bytes[0], b'\\' | b'/')
        && matches!(bytes[1], b'\\' | b'/')
    {
        return true;
    }
    raw.starts_with("\\??\\") || raw.starts_with("/??/")
}

/// Returns `true` when `path` is a UNC share, POSIX `//` network path, or Win32 device/verbatim
/// namespace path (e.g. `\\server\share`, `//server/share`, `\\?\UNC\...`, `\\.\...`).
pub fn is_unc_or_device_path(path: &Path) -> bool {
    if let Some(s) = path.to_str()
        && is_unc_or_device_path_str(s)
    {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let b = path.as_os_str().as_bytes();
        if b.len() >= 2 && matches!(b[0], b'/' | b'\\') && matches!(b[1], b'/' | b'\\') {
            return true;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut it = path.as_os_str().encode_wide();
        if let (Some(c0), Some(c1)) = (it.next(), it.next())
            && (c0 == u16::from(b'\\') || c0 == u16::from(b'/'))
            && (c1 == u16::from(b'\\') || c1 == u16::from(b'/'))
        {
            return true;
        }
    }
    for comp in path.components() {
        if let Component::Prefix(prefix) = comp {
            use std::path::Prefix;
            if matches!(
                prefix.kind(),
                Prefix::UNC(_, _)
                    | Prefix::VerbatimUNC(_, _)
                    | Prefix::DeviceNS(_)
                    | Prefix::Verbatim(_)
            ) {
                return true;
            }
        }
    }
    false
}

fn resolve_candidate_path(candidate: &str, cwd: Option<&str>) -> Option<PathBuf> {
    if candidate.is_empty()
        || candidate.len() > MAX_LOCAL_FILE_PATH_BYTES
        || candidate.chars().any(|c| c.is_control())
        || is_unc_or_device_path_str(candidate)
    {
        return None;
    }

    // Home directory expansion (`~`, `~/...`, `~\...`).
    if candidate == "~" {
        let home = user_home_dir()?;
        if is_unc_or_device_path(&home) {
            return None;
        }
        return Some(normalize_lexical_path(&home));
    }
    if let Some(rest) = candidate
        .strip_prefix("~/")
        .or_else(|| candidate.strip_prefix("~\\"))
    {
        if is_unc_or_device_path_str(rest) {
            return None;
        }
        let home = user_home_dir()?;
        if is_unc_or_device_path(&home) {
            return None;
        }
        let joined = home.join(rest);
        if is_unc_or_device_path(&joined) {
            return None;
        }
        return Some(normalize_lexical_path(&joined));
    }

    // Absolute paths (native or explicit Unix/Windows drive root).
    let p = Path::new(candidate);
    if is_unc_or_device_path(p) {
        return None;
    }
    if p.is_absolute() || candidate.starts_with('/') || is_windows_drive_path(candidate) {
        let norm = normalize_lexical_path(p);
        return (!is_unc_or_device_path(&norm)).then_some(norm);
    }

    // Relative paths MUST resolve against the tab's CWD — never the GUI process's own CWD.
    let base = cwd.map(str::trim).filter(|c| !c.is_empty())?;
    if is_unc_or_device_path_str(base) {
        return None;
    }
    let joined = Path::new(base).join(candidate);
    if is_unc_or_device_path(&joined) {
        return None;
    }
    let norm = normalize_lexical_path(&joined);
    (!is_unc_or_device_path(&norm)).then_some(norm)
}

/// Resolves a raw terminal path token against `cwd` (or `~` / absolute path), strips optional
/// line/column suffixes, lexically normalizes `.` / `..`, and verifies existence via `exists`.
pub fn resolve_local_file_path<F>(
    raw: &str,
    cwd: Option<&str>,
    mut exists: F,
) -> Option<(PathBuf, Option<u32>, Option<u32>)>
where
    F: FnMut(&Path) -> bool,
{
    if raw.is_empty()
        || raw.len() > MAX_LOCAL_FILE_PATH_BYTES
        || raw.chars().any(|c| c.is_control())
        || is_unc_or_device_path_str(raw)
    {
        return None;
    }

    let (stripped, line, col) = strip_file_location_suffix(raw);
    if let Some(resolved) = resolve_candidate_path(stripped, cwd)
        && !is_unc_or_device_path(&resolved)
        && exists(&resolved)
    {
        return Some((resolved, line, col));
    }

    // Fallback when a literal filename contains `:42` or `(1)` etc.
    if stripped.len() != raw.len()
        && let Some(resolved) = resolve_candidate_path(raw, cwd)
        && !is_unc_or_device_path(&resolved)
        && exists(&resolved)
    {
        return Some((resolved, None, None));
    }

    None
}

/// Parses an OSC 8 `file://` URI into a local `PathBuf`, permitting only an empty host or
/// `localhost` and rejecting control characters / NUL bytes / non-local UNC paths.
pub fn parse_file_url_to_local_path(uri: &str) -> Option<PathBuf> {
    let trimmed = uri.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_LOCAL_FILE_PATH_BYTES * 3
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let rest = strip_ascii_prefix(trimmed, "file://")?;
    let slash_idx = rest.find('/')?;
    let host = &rest[..slash_idx];
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let raw_path = &rest[slash_idx..];
    // Strip query/fragment if present (e.g. `file:///foo/bar.rs#L10`).
    let path_only = raw_path.split(['?', '#']).next().unwrap_or(raw_path);
    let decoded = percent_decode_utf8(path_only)?;
    if decoded.is_empty()
        || decoded.len() > MAX_LOCAL_FILE_PATH_BYTES
        || decoded.chars().any(|c| c.is_control())
    {
        return None;
    }
    // P1-4: Reject UNC/network/device paths BEFORE stripping leading slashes or normalizing
    // (blocks `file:////evil/share/x`, `file://localhost//evil/share/x`,
    // `file:///%5C%5Cevil%5Cshare%5Cx`, `file:///\\?\UNC\...`, `file:///\evil\share`).
    if is_unc_or_device_path_str(&decoded)
        || decoded
            .strip_prefix('/')
            .is_some_and(|tail| tail.starts_with('\\') || is_unc_or_device_path_str(tail))
    {
        return None;
    }
    // Strip leading `/` before a Windows drive letter (`file:///C:/Users/...` -> `C:/Users/...`).
    let normalized_str = if decoded.starts_with('/') && is_windows_drive_path(&decoded[1..]) {
        &decoded[1..]
    } else {
        decoded.as_str()
    };
    if is_unc_or_device_path_str(normalized_str) {
        return None;
    }
    let raw_p = Path::new(normalized_str);
    if is_unc_or_device_path(raw_p) {
        return None;
    }
    let norm = normalize_lexical_path(raw_p);
    (!is_unc_or_device_path(&norm)).then_some(norm)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Resolves an actionable URL at viewport cell `(col, row)` using O(1) OSC 8 lookup first,
/// falling back to a bounded (`<= 64`-row) soft-wrapped logical-line linear scan cached by
/// `(tab_id, viewport_gen, logical_start_row)`.
///
/// Legacy wrapper with local file resolution disabled (`LocalFileContext::default()`).
pub fn match_at(
    term: &Terminal,
    cache: &mut LogicalLineCache,
    tab_id: &str,
    viewport_gen: u64,
    col: u16,
    row: u16,
) -> Option<ContentMatch> {
    match_at_with_context(
        term,
        cache,
        tab_id,
        viewport_gen,
        col,
        row,
        LocalFileContext::default(),
    )
}

/// Resolves an actionable URL or verified local file path at viewport cell `(col, row)`,
/// using a short per-path TTL existence cache and rejecting UNC/device paths before any `stat()`.
pub fn match_at_with_context(
    term: &Terminal,
    cache: &mut LogicalLineCache,
    tab_id: &str,
    viewport_gen: u64,
    col: u16,
    row: u16,
    ctx: LocalFileContext<'_>,
) -> Option<ContentMatch> {
    let mut path_cache = std::mem::take(&mut cache.path_exists_cache);
    let now = Instant::now();
    let res = match_at_with_context_and_exists(
        term,
        cache,
        tab_id,
        viewport_gen,
        col,
        row,
        ctx,
        |p| {
            if is_unc_or_device_path(p) {
                return false;
            }
            if let Some(&(checked_at, exists)) = path_cache.get(p)
                && now.duration_since(checked_at) < PATH_EXISTS_CACHE_TTL
            {
                return exists;
            }
            if path_cache.len() >= PATH_EXISTS_CACHE_MAX_ENTRIES {
                path_cache.retain(|_, (ts, _)| now.duration_since(*ts) < PATH_EXISTS_CACHE_TTL);
                if path_cache.len() >= PATH_EXISTS_CACHE_MAX_ENTRIES {
                    path_cache.clear();
                }
            }
            let exists = std::fs::metadata(p).is_ok();
            path_cache.insert(p.to_path_buf(), (now, exists));
            exists
        },
    );
    cache.path_exists_cache = path_cache;
    res
}

/// Deterministic variant of [`match_at_with_context`] with an injectable filesystem existence
/// predicate for unit tests.
#[allow(clippy::too_many_arguments)]
pub fn match_at_with_context_and_exists<F>(
    term: &Terminal,
    cache: &mut LogicalLineCache,
    tab_id: &str,
    viewport_gen: u64,
    col: u16,
    row: u16,
    ctx: LocalFileContext<'_>,
    mut exists: F,
) -> Option<ContentMatch>
where
    F: FnMut(&Path) -> bool,
{
    let norm_cwd = ctx.cwd.map(str::trim).filter(|c| !c.is_empty());

    // 0. Fast-path cache lookup (ZERO FFI calls & ZERO stat() calls on repeated hover!)
    if let Some(osc8) = &cache.osc8_hit
        && osc8.tab_id == tab_id
        && osc8.viewport_gen == viewport_gen
        && osc8.cwd.as_deref() == norm_cwd
        && osc8.allow_local_files == ctx.allow_local_files
        && osc8
            .content_match
            .segments
            .iter()
            .any(|s| s.contains(col, row))
    {
        return Some(osc8.content_match.clone());
    }

    if let Some(line) = &cache.line
        && line.tab_id == tab_id
        && line.viewport_gen == viewport_gen
        && line.cwd.as_deref() == norm_cwd
        && line.allow_local_files == ctx.allow_local_files
        && row >= line.logical_start_row
        && row <= line.logical_end_row
    {
        return find_match_in_slice(&line.matches, col, row);
    }

    let (cols, rows) = term.size();
    if cols == 0 || rows == 0 || col >= cols || row >= rows {
        return None;
    }

    // 1. O(1) OSC 8 hyperlink fast check via row flag pruning + single-cell URI read.
    cache.ffi_reads = cache.ffi_reads.saturating_add(1);
    let row_flags = term.viewport_row_flags(row)?;
    if row_flags.has_hyperlink {
        cache.ffi_reads = cache.ffi_reads.saturating_add(1);
        if let Some(uri) = term.viewport_cell_hyperlink_uri(col, row)
            && let Some(action) = resolve_osc8_uri(&uri, ctx.allow_local_files, &mut cache.stat_checks, &mut exists)
        {
            let (logical_start_row, segments) =
                expand_osc8_segments(term, cache, cols, rows, col, row, &uri);
            if !segments.is_empty() {
                let m = ContentMatch { action, segments };
                cache.osc8_hit = Some(CachedOsc8Span {
                    tab_id: tab_id.to_string(),
                    viewport_gen,
                    logical_start_row,
                    cwd: norm_cwd.map(str::to_string),
                    allow_local_files: ctx.allow_local_files,
                    content_match: m.clone(),
                });
                return Some(m);
            }
        }
    }

    // 2. Soft-wrap walk backward and forward up to MAX_SOFT_WRAP_ROWS (64).
    let mut start_row = row;
    let mut start_flags = row_flags;
    let mut row_count: usize = 1;
    let mut exceeded_cap = false;

    while start_flags.wrap_continuation {
        if start_row == 0 {
            break;
        }
        if row_count >= MAX_SOFT_WRAP_ROWS {
            exceeded_cap = true;
            break;
        }
        let prev_row = start_row - 1;
        cache.ffi_reads = cache.ffi_reads.saturating_add(1);
        let Some(prev_flags) = term.viewport_row_flags(prev_row) else {
            break;
        };
        if !prev_flags.wrap {
            break;
        }
        start_row = prev_row;
        start_flags = prev_flags;
        row_count += 1;
    }

    let mut end_row = row;
    let mut end_flags = row_flags;
    if !exceeded_cap {
        while end_flags.wrap {
            if end_row + 1 >= rows {
                break;
            }
            if row_count >= MAX_SOFT_WRAP_ROWS {
                exceeded_cap = true;
                break;
            }
            let next_row = end_row + 1;
            cache.ffi_reads = cache.ffi_reads.saturating_add(1);
            let Some(next_flags) = term.viewport_row_flags(next_row) else {
                break;
            };
            if !next_flags.wrap_continuation {
                break;
            }
            end_row = next_row;
            end_flags = next_flags;
            row_count += 1;
        }
    }

    if exceeded_cap {
        cache.line = Some(CachedLogicalLine {
            tab_id: tab_id.to_string(),
            viewport_gen,
            logical_start_row: start_row,
            logical_end_row: end_row,
            cwd: norm_cwd.map(str::to_string),
            allow_local_files: ctx.allow_local_files,
            matches: Vec::new(),
        });
        return None;
    }

    // 3. Read all rows of the logical line once and scan linearly in priority order.
    let mut logical_cells: Vec<LogicalCell> = Vec::with_capacity(row_count * usize::from(cols));
    for r in start_row..=end_row {
        cache.ffi_reads = cache.ffi_reads.saturating_add(1);
        let row_cells = term.viewport_row_cells(r);
        let mut idx = 0usize;
        while idx < row_cells.len() {
            let cell = &row_cells[idx];
            if cell.wide_spacer {
                idx += 1;
                continue;
            }
            let width: u16 = if row_cells
                .get(idx + 1)
                .is_some_and(|next| next.wide_spacer)
            {
                2
            } else {
                1
            };
            logical_cells.push(LogicalCell {
                row: r,
                col: cell.col,
                width,
                ch: cell.codepoint,
                grapheme: cell.grapheme.clone(),
                underlined: cell.underlined,
                has_hyperlink: cell.has_hyperlink,
            });
            idx += 1;
        }
    }

    let mut occupied = vec![false; logical_cells.len()];
    let mut all_matches: Vec<ContentMatch> = Vec::new();

    // Priority 1: OSC 8 hyperlinks (`http://`, `https://`, `mailto:`, and local `file://`).
    collect_osc8_matches_in_logical_line(
        term,
        cache,
        &logical_cells,
        ctx.allow_local_files,
        &mut exists,
        &mut occupied,
        &mut all_matches,
    );

    let clipped_top = start_row == 0 && start_flags.wrap_continuation;
    let clipped_bottom = end_row + 1 >= rows && end_flags.wrap;

    // Priority 2: SGR-underlined local file spans (whole-span first, then tokenization fallback).
    if ctx.allow_local_files {
        let mut scan = FileScanCtx {
            cells: &logical_cells,
            cwd: norm_cwd,
            stat_checks: &mut cache.stat_checks,
            exists: &mut exists,
            occupied: &mut occupied,
            out: &mut all_matches,
        };
        scan_underlined_local_files(&mut scan);
    }

    // Priority 3: Plain-text URLs (`http://`, `https://`, `mailto:`).
    scan_plain_urls(
        &logical_cells,
        clipped_top,
        clipped_bottom,
        &mut occupied,
        &mut all_matches,
    );

    // Priority 4: Plain (non-underlined) existing local file paths.
    if ctx.allow_local_files {
        let mut scan = FileScanCtx {
            cells: &logical_cells,
            cwd: norm_cwd,
            stat_checks: &mut cache.stat_checks,
            exists: &mut exists,
            occupied: &mut occupied,
            out: &mut all_matches,
        };
        scan_plain_local_files(&mut scan);
    }

    let result = find_match_in_slice(&all_matches, col, row);
    cache.line = Some(CachedLogicalLine {
        tab_id: tab_id.to_string(),
        viewport_gen,
        logical_start_row: start_row,
        logical_end_row: end_row,
        cwd: norm_cwd.map(str::to_string),
        allow_local_files: ctx.allow_local_files,
        matches: all_matches,
    });
    result
}

fn resolve_osc8_uri<F>(
    uri: &str,
    allow_local_files: bool,
    stat_checks: &mut u64,
    exists: &mut F,
) -> Option<ContentAction>
where
    F: FnMut(&Path) -> bool,
{
    if is_safe_external_url(uri) {
        return Some(ContentAction::OpenUrl {
            url: uri.to_string(),
            is_explicit_underline: true,
        });
    }
    if allow_local_files
        && let Some(path) = parse_file_url_to_local_path(uri)
        && !is_unc_or_device_path(&path)
    {
        *stat_checks = stat_checks.saturating_add(1);
        if exists(&path) {
            return Some(ContentAction::OpenLocalFile {
                path,
                line: None,
                col: None,
                is_explicit_underline: true,
            });
        }
    }
    None
}

#[derive(Debug, Clone)]
struct LogicalCell {
    row: u16,
    col: u16,
    width: u16,
    ch: char,
    grapheme: Option<Box<str>>,
    underlined: bool,
    has_hyperlink: bool,
}

fn collect_cells_text(slice: &[LogicalCell]) -> String {
    let mut out = String::with_capacity(slice.len());
    for cell in slice {
        if let Some(ref g) = cell.grapheme {
            out.push_str(g);
        } else {
            out.push(cell.ch);
        }
    }
    out
}

fn find_match_in_slice(matches: &[ContentMatch], col: u16, row: u16) -> Option<ContentMatch> {
    matches
        .iter()
        .find(|m| m.segments.iter().any(|s| s.contains(col, row)))
        .cloned()
}

fn expand_osc8_segments(
    term: &Terminal,
    cache: &mut LogicalLineCache,
    cols: u16,
    rows: u16,
    col: u16,
    row: u16,
    target_uri: &str,
) -> (u16, Vec<CellSpan>) {
    let mut left_cells: Vec<(u16, u16)> = Vec::new();
    let mut r = row;
    let mut c = col;
    let mut walked_rows: usize = 1;

    loop {
        if c > 0 {
            c -= 1;
        } else {
            if r == 0 || walked_rows >= MAX_SOFT_WRAP_ROWS {
                break;
            }
            cache.ffi_reads = cache.ffi_reads.saturating_add(1);
            let Some(cur_f) = term.viewport_row_flags(r) else {
                break;
            };
            if !cur_f.wrap_continuation {
                break;
            }
            let prev_r = r - 1;
            cache.ffi_reads = cache.ffi_reads.saturating_add(1);
            let Some(prev_f) = term.viewport_row_flags(prev_r) else {
                break;
            };
            if !prev_f.wrap || !prev_f.has_hyperlink {
                break;
            }
            r = prev_r;
            c = cols - 1;
            walked_rows += 1;
        }

        cache.ffi_reads = cache.ffi_reads.saturating_add(1);
        match term.viewport_cell_hyperlink_uri(c, r) {
            Some(ref u) if u == target_uri => left_cells.push((r, c)),
            _ => break,
        }
    }
    left_cells.reverse();
    left_cells.push((row, col));

    let mut r = row;
    let mut c = col;
    loop {
        if c + 1 < cols {
            c += 1;
        } else {
            if r + 1 >= rows || walked_rows >= MAX_SOFT_WRAP_ROWS {
                break;
            }
            cache.ffi_reads = cache.ffi_reads.saturating_add(1);
            let Some(cur_f) = term.viewport_row_flags(r) else {
                break;
            };
            if !cur_f.wrap {
                break;
            }
            let next_r = r + 1;
            cache.ffi_reads = cache.ffi_reads.saturating_add(1);
            let Some(next_f) = term.viewport_row_flags(next_r) else {
                break;
            };
            if !next_f.wrap_continuation || !next_f.has_hyperlink {
                break;
            }
            r = next_r;
            c = 0;
            walked_rows += 1;
        }

        cache.ffi_reads = cache.ffi_reads.saturating_add(1);
        match term.viewport_cell_hyperlink_uri(c, r) {
            Some(ref u) if u == target_uri => left_cells.push((r, c)),
            _ => break,
        }
    }

    let start_row = left_cells.first().map(|(rr, _)| *rr).unwrap_or(row);
    let mut segments: Vec<CellSpan> = Vec::new();
    for (rr, cc) in left_cells {
        if let Some(last) = segments.last_mut()
            && last.row == rr
            && last.col_end == cc
        {
            last.col_end = cc + 1;
            continue;
        }
        segments.push(CellSpan {
            row: rr,
            col_start: cc,
            col_end: cc + 1,
        });
    }
    (start_row, segments)
}

fn collect_osc8_matches_in_logical_line<F>(
    term: &Terminal,
    cache: &mut LogicalLineCache,
    cells: &[LogicalCell],
    allow_local_files: bool,
    exists: &mut F,
    occupied: &mut [bool],
    out: &mut Vec<ContentMatch>,
) where
    F: FnMut(&Path) -> bool,
{
    let mut i = 0usize;
    while i < cells.len() {
        if !cells[i].has_hyperlink {
            i += 1;
            continue;
        }
        cache.ffi_reads = cache.ffi_reads.saturating_add(1);
        let Some(uri) = term.viewport_cell_hyperlink_uri(cells[i].col, cells[i].row) else {
            i += 1;
            continue;
        };
        let start = i;
        i += 1;
        while i < cells.len() && cells[i].has_hyperlink {
            cache.ffi_reads = cache.ffi_reads.saturating_add(1);
            match term.viewport_cell_hyperlink_uri(cells[i].col, cells[i].row) {
                Some(ref next_uri) if next_uri == &uri => i += 1,
                _ => break,
            }
        }
        if let Some(action) = resolve_osc8_uri(&uri, allow_local_files, &mut cache.stat_checks, exists) {
            let segments = build_cell_spans(&cells[start..i]);
            if !segments.is_empty() {
                for occ in &mut occupied[start..i] {
                    *occ = true;
                }
                out.push(ContentMatch { action, segments });
            }
        }
    }
}

fn trim_wrapped_cell_range(cells: &[LogicalCell], mut start: usize, mut end: usize) -> (usize, usize) {
    // 1. Trim leading and trailing whitespace / NUL.
    while start < end && (cells[start].ch.is_whitespace() || cells[start].ch == '\0') {
        start += 1;
    }
    while end > start && (cells[end - 1].ch.is_whitespace() || cells[end - 1].ch == '\0') {
        end -= 1;
    }

    // 2. Strip matching paired wrappers (`"..."`, `'...'`, `` `...` ``, `(...)`, `[...]`, `<...>`).
    loop {
        if end <= start + 1 {
            break;
        }
        let first = cells[start].ch;
        let last = cells[end - 1].ch;
        let paired = matches!(
            (first, last),
            ('`', '`')
                | ('"', '"')
                | ('\'', '\'')
                | ('(', ')')
                | ('[', ']')
                | ('<', '>')
        );
        if paired {
            start += 1;
            end -= 1;
            while start < end && cells[start].ch.is_whitespace() {
                start += 1;
            }
            while end > start && cells[end - 1].ch.is_whitespace() {
                end -= 1;
            }
        } else {
            break;
        }
    }

    // 3. Strip stray leading wrapper chars and trailing sentence punctuation.
    while start < end && matches!(cells[start].ch, '`' | '"' | '\'' | '(' | '[' | '<') {
        start += 1;
    }
    while end > start {
        let last = cells[end - 1].ch;
        match last {
            ',' | ';' | '!' | '?' | '`' | '"' | '\'' | ']' | '>' => end -= 1,
            ')' => {
                // Keep balanced `(...)` (e.g. `foo.rs(42, 8)`), drop unmatched `)`.
                let (opens, closes) = count_pair(cells, start, end, '(', ')');
                if closes > opens {
                    end -= 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }

    (start, end)
}

fn is_url_scheme_text(s: &str) -> bool {
    strip_ascii_prefix(s, "https://").is_some()
        || strip_ascii_prefix(s, "http://").is_some()
        || strip_ascii_prefix(s, "mailto:").is_some()
}

fn looks_like_file_path_token(raw: &str) -> bool {
    if raw.is_empty() || is_url_scheme_text(raw) || is_unc_or_device_path_str(raw) {
        return false;
    }
    let (base, _, _) = strip_file_location_suffix(raw);
    if base.is_empty() || base == "." || base == ".." || is_unc_or_device_path_str(base) {
        return false;
    }
    if base.contains('/')
        || base.contains('\\')
        || base.starts_with("./")
        || base.starts_with("../")
        || base.starts_with("~/")
    {
        return true;
    }
    // Check dotfile (`.gitignore`, `.env`) or filename with 1..=8-char alpha-containing extension.
    if let Some(dot_idx) = base.rfind('.') {
        if dot_idx == 0 {
            let rest = &base[1..];
            return rest.len() >= 2
                && rest.len() <= 32
                && rest.bytes().next().is_some_and(|b| b.is_ascii_alphabetic());
        }
        let ext = &base[dot_idx + 1..];
        return !ext.is_empty()
            && ext.len() <= 8
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            && ext.bytes().any(|b| b.is_ascii_alphabetic());
    }
    false
}

struct FileScanCtx<'a, F> {
    cells: &'a [LogicalCell],
    cwd: Option<&'a str>,
    stat_checks: &'a mut u64,
    exists: &'a mut F,
    occupied: &'a mut [bool],
    out: &'a mut Vec<ContentMatch>,
}

fn try_match_file_span<F>(
    scan: &mut FileScanCtx<'_, F>,
    start: usize,
    end: usize,
    is_explicit_underline: bool,
) -> bool
where
    F: FnMut(&Path) -> bool,
{
    if start >= end {
        return false;
    }
    let text = collect_cells_text(&scan.cells[start..end]);
    if is_url_scheme_text(&text) {
        return false;
    }

    // Try exact trimmed text first, then without a trailing sentence period `.`.
    let try_range = |t_end: usize,
                     cand: &str,
                     cwd: Option<&str>,
                     stat_checks: &mut u64,
                     exists: &mut F|
     -> Option<(usize, PathBuf, Option<u32>, Option<u32>)> {
        let mut checked = |p: &Path| {
            *stat_checks = stat_checks.saturating_add(1);
            exists(p)
        };
        resolve_local_file_path(cand, cwd, &mut checked)
            .map(|(path, line, col)| (t_end, path, line, col))
    };

    let matched = try_range(end, &text, scan.cwd, scan.stat_checks, scan.exists).or_else(|| {
        if text.ends_with('.') && end > start + 1 {
            let mut cut = end;
            while cut > start
                && scan.cells[cut - 1].grapheme.is_none()
                && scan.cells[cut - 1].ch == '.'
            {
                cut -= 1;
            }
            if cut < end && cut > start {
                let trimmed_dot = collect_cells_text(&scan.cells[start..cut]);
                if !trimmed_dot.is_empty() {
                    return try_range(cut, &trimmed_dot, scan.cwd, scan.stat_checks, scan.exists);
                }
            }
        }
        None
    });

    if let Some((hit_end, path, line, col)) = matched {
        let segments = build_cell_spans(&scan.cells[start..hit_end]);
        if !segments.is_empty() {
            for occ in &mut scan.occupied[start..hit_end] {
                *occ = true;
            }
            scan.out.push(ContentMatch {
                action: ContentAction::OpenLocalFile {
                    path,
                    line,
                    col,
                    is_explicit_underline,
                },
                segments,
            });
            return true;
        }
    }
    false
}

fn is_path_token_separator(ch: char) -> bool {
    ch.is_whitespace()
        || ch == '\0'
        || matches!(
            ch,
            '"' | '\'' | '`' | '[' | ']' | '{' | '}' | '<' | '>' | '|' | ',' | ';'
        )
}

fn tokenize_and_scan_file_paths<F>(
    scan: &mut FileScanCtx<'_, F>,
    range_start: usize,
    range_end: usize,
    is_explicit_underline: bool,
) where
    F: FnMut(&Path) -> bool,
{
    let mut i = range_start;
    while i < range_end {
        if scan.occupied[i] || is_path_token_separator(scan.cells[i].ch) {
            i += 1;
            continue;
        }
        let tok_start = i;
        while i < range_end && !scan.occupied[i] && !is_path_token_separator(scan.cells[i].ch) {
            i += 1;
        }
        let tok_end = i;

        let (t_start, t_end) = trim_wrapped_cell_range(scan.cells, tok_start, tok_end);
        if t_start >= t_end {
            continue;
        }
        let token_text = collect_cells_text(&scan.cells[t_start..t_end]);
        let candidate_for_heuristic = token_text.trim_end_matches('.');
        if !looks_like_file_path_token(candidate_for_heuristic) {
            continue;
        }
        let _ = try_match_file_span(scan, t_start, t_end, is_explicit_underline);
    }
}

fn scan_underlined_local_files<F>(scan: &mut FileScanCtx<'_, F>)
where
    F: FnMut(&Path) -> bool,
{
    let len = scan.cells.len();
    let mut i = 0usize;
    while i < len {
        if !scan.cells[i].underlined || scan.occupied[i] {
            i += 1;
            continue;
        }
        let run_start = i;
        while i < len && scan.cells[i].underlined && !scan.occupied[i] {
            i += 1;
        }
        let run_end = i;

        let (t_start, t_end) = trim_wrapped_cell_range(scan.cells, run_start, run_end);
        if t_start >= t_end {
            continue;
        }

        // 1. Whole-span first (supports underlined filenames containing spaces like `My Report.pdf`).
        let whole_text = collect_cells_text(&scan.cells[t_start..t_end]);
        if is_url_scheme_text(&whole_text) {
            continue;
        }
        if whole_text.len() <= MAX_LOCAL_FILE_PATH_BYTES
            && try_match_file_span(scan, t_start, t_end, true)
        {
            continue;
        }

        // 2. Tokenization fallback (e.g. an entire underlined sentence containing a relative path).
        tokenize_and_scan_file_paths(scan, run_start, run_end, true);
    }
}

fn scan_plain_local_files<F>(scan: &mut FileScanCtx<'_, F>)
where
    F: FnMut(&Path) -> bool,
{
    let len = scan.cells.len();
    tokenize_and_scan_file_paths(scan, 0, len, false);
}

fn scan_plain_urls(
    cells: &[LogicalCell],
    clipped_top: bool,
    clipped_bottom: bool,
    occupied: &mut [bool],
    out: &mut Vec<ContentMatch>,
) {
    let len = cells.len();
    let mut i = 0usize;

    while i < len {
        if occupied[i] {
            i += 1;
            continue;
        }
        let Some(scheme_len) = match_scheme_at(cells, i) else {
            i += 1;
            continue;
        };
        if i > 0 && cells[i - 1].ch.is_ascii_alphanumeric() {
            i += 1;
            continue;
        }

        let mut end = i + scheme_len;
        while end < len && !occupied[end] && is_url_body_char(cells[end].ch) {
            end += 1;
        }

        // Trim unmatched trailing delimiters & trailing punctuation cleanly.
        end = trim_url_end(cells, i, end);
        if end <= i + scheme_len {
            i += scheme_len;
            continue;
        }

        // Reject plain URLs truncated at viewport top/bottom soft-wrap edges.
        if (clipped_top && i == 0) || (clipped_bottom && end == len) {
            i = end;
            continue;
        }

        let url = collect_cells_text(&cells[i..end]);
        if is_safe_external_url(&url) {
            let is_explicit_underline = cells[i..end].iter().all(|c| c.underlined);
            let segments = build_cell_spans(&cells[i..end]);
            if !segments.is_empty() {
                for occ in &mut occupied[i..end] {
                    *occ = true;
                }
                out.push(ContentMatch {
                    action: ContentAction::OpenUrl {
                        url,
                        is_explicit_underline,
                    },
                    segments,
                });
            }
        }

        i = end;
    }
}

fn match_scheme_at(cells: &[LogicalCell], start: usize) -> Option<usize> {
    for prefix in ["https://", "http://", "mailto:"] {
        let plen = prefix.len();
        if start + plen <= cells.len()
            && prefix.bytes().enumerate().all(|(k, b)| {
                cells[start + k].ch.is_ascii()
                    && (cells[start + k].ch as u8).eq_ignore_ascii_case(&b)
            })
        {
            return Some(plen);
        }
    }
    None
}

fn is_url_body_char(ch: char) -> bool {
    if ch.is_control() || ch.is_whitespace() || !ch.is_ascii() {
        return false;
    }
    !matches!(ch, '<' | '>' | '"' | '`' | '{' | '}' | '|' | '^' | '\\')
}

fn trim_url_end(cells: &[LogicalCell], start: usize, mut end: usize) -> usize {
    while end > start {
        let last = cells[end - 1].ch;
        match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' => {
                end -= 1;
            }
            ')' => {
                let (opens, closes) = count_pair(cells, start, end, '(', ')');
                if closes > opens {
                    end -= 1;
                } else {
                    break;
                }
            }
            ']' => {
                let (opens, closes) = count_pair(cells, start, end, '[', ']');
                if closes > opens {
                    end -= 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    end
}

fn count_pair(
    cells: &[LogicalCell],
    start: usize,
    end: usize,
    open: char,
    close: char,
) -> (usize, usize) {
    let mut opens = 0usize;
    let mut closes = 0usize;
    for c in &cells[start..end] {
        if c.ch == open {
            opens += 1;
        } else if c.ch == close {
            closes += 1;
        }
    }
    (opens, closes)
}

fn build_cell_spans(slice: &[LogicalCell]) -> Vec<CellSpan> {
    let mut segments: Vec<CellSpan> = Vec::new();
    for cell in slice {
        let col_end = cell.col.saturating_add(cell.width.max(1));
        if let Some(last) = segments.last_mut()
            && last.row == cell.row
            && last.col_end == cell.col
        {
            last.col_end = col_end;
            continue;
        }
        segments.push(CellSpan {
            row: cell.row,
            col_start: cell.col,
            col_end,
        });
    }
    segments
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    debug_assert!(prefix.is_ascii());
    let prefix_bytes = prefix.as_bytes();
    if s.as_bytes()
        .get(..prefix_bytes.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix_bytes))
    {
        // `prefix` is ASCII and matched byte-for-byte, so `prefix_bytes.len()` is guaranteed
        // to be a UTF-8 char boundary in `s`.
        Some(&s[prefix_bytes.len()..])
    } else {
        None
    }
}

fn is_valid_http_rest(rest: &str) -> bool {
    if rest.is_empty() {
        return false;
    }
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..host_end];
    if authority.is_empty() {
        return false;
    }
    // Strip optional userinfo (`user@host`).
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .find(']')
            .map(|idx| &host_port[1..idx])
            .unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    !host.is_empty() && !host.starts_with('.') && host.chars().all(|c| !c.is_whitespace())
}

fn is_valid_mailto_rest(rest: &str) -> bool {
    let addr = rest.split('?').next().unwrap_or("");
    let Some((local, domain)) = addr.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && domain.contains('.') && !domain.starts_with('.')
}

fn normalize_search_query(raw: &str) -> String {
    let mut collapsed = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() && !ch.is_whitespace() {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    let trimmed = collapsed.trim();
    if trimmed.len() <= MAX_SEARCH_QUERY_BYTES {
        return trimmed.to_string();
    }
    let mut end = MAX_SEARCH_QUERY_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].trim_end().to_string()
}

/// RFC 3986 percent-encoding: leaves unreserved `A-Z a-z 0-9 - _ . ~` unescaped
/// and encodes every other UTF-8 byte as uppercase `%XX`.
pub fn percent_encode_rfc3986(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() * 3 / 2);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}
