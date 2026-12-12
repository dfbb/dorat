//! Zero-scroll-overhead on-demand screen content processor.
//!
//! NEVER invoked during `Terminal::feed()`, `RenderState::update()`, scroll, or
//! frame drawing. Runs strictly on demand for mouse hover, stationary modifier
//! changes, and click release, caching the active logical line by
//! `(tab_id, viewport_gen, logical_start_row)` so repeated horizontal cursor
//! motion across the same logical line incurs zero VT FFI calls.

use dorat_core::config::is_valid_search_url_template;
use dorat_vt::Terminal;

/// Maximum number of soft-wrapped viewport rows walked when reconstructing a
/// logical line for plain-text URL scanning.
pub const MAX_SOFT_WRAP_ROWS: usize = 64;

/// Maximum UTF-8 byte length of a selection query passed into search URL templates.
pub const MAX_SEARCH_QUERY_BYTES: usize = 2048;

/// Action resolved for a matched screen content span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentAction {
    OpenUrl {
        url: String,
        /// `true` for OSC 8 explicit hyperlinks or plain URLs where every cell
        /// carries ANSI SGR underline styling.
        is_explicit_underline: bool,
    },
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
    matches: Vec<ContentMatch>,
}

#[derive(Debug, Clone)]
struct CachedOsc8Span {
    tab_id: String,
    viewport_gen: u64,
    logical_start_row: u16,
    content_match: ContentMatch,
}

/// Single-entry cache keyed by `(tab_id, viewport_gen, logical_start_row)` eliminating
/// repeated VT FFI calls while the pointer moves horizontally along the same logical line.
#[derive(Debug, Default, Clone)]
pub struct LogicalLineCache {
    osc8_hit: Option<CachedOsc8Span>,
    line: Option<CachedLogicalLine>,
    ffi_reads: u64,
}

impl LogicalLineCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.osc8_hit = None;
        self.line = None;
    }

    /// Total VT FFI reads performed through this cache (exposed for cache-hit unit tests).
    pub fn ffi_reads(&self) -> u64 {
        self.ffi_reads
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

/// Resolves an actionable URL at viewport cell `(col, row)` using O(1) OSC 8 lookup first,
/// falling back to a bounded (`<= 64`-row) soft-wrapped logical-line linear scan cached by
/// `(tab_id, viewport_gen, logical_start_row)`.
pub fn match_at(
    term: &Terminal,
    cache: &mut LogicalLineCache,
    tab_id: &str,
    viewport_gen: u64,
    col: u16,
    row: u16,
) -> Option<ContentMatch> {
    // 0. Fast-path cache lookup (ZERO FFI calls on repeated hover along same logical line!)
    if let Some(osc8) = &cache.osc8_hit
        && osc8.tab_id == tab_id
        && osc8.viewport_gen == viewport_gen
        && osc8.content_match.segments.iter().any(|s| s.contains(col, row))
    {
        return Some(osc8.content_match.clone());
    }

    if let Some(line) = &cache.line
        && line.tab_id == tab_id
        && line.viewport_gen == viewport_gen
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
            && is_safe_external_url(&uri)
        {
            let (logical_start_row, segments) =
                expand_osc8_segments(term, cache, cols, rows, col, row, &uri);
            if !segments.is_empty() {
                let m = ContentMatch {
                    action: ContentAction::OpenUrl {
                        url: uri,
                        is_explicit_underline: true,
                    },
                    segments,
                };
                cache.osc8_hit = Some(CachedOsc8Span {
                    tab_id: tab_id.to_string(),
                    viewport_gen,
                    logical_start_row,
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
        // Logical line is STILL wrapped past the 64-row cap: reject plain-text hit and cache empty.
        cache.line = Some(CachedLogicalLine {
            tab_id: tab_id.to_string(),
            viewport_gen,
            logical_start_row: start_row,
            logical_end_row: end_row,
            matches: Vec::new(),
        });
        return None;
    }

    // 3. Read all rows of the logical line once and scan linearly (zero backtracking).
    let mut logical_cells: Vec<LogicalCell> = Vec::with_capacity(row_count * usize::from(cols));
    let mut osc8_matches: Vec<ContentMatch> = Vec::new();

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
                underlined: cell.underlined,
                has_hyperlink: cell.has_hyperlink,
            });
            idx += 1;
        }
    }

    // Collect any OSC 8 spans inside the cached logical line so subsequent horizontal moves
    // over OSC 8 links on the same line also hit cache with 0 FFI reads!
    collect_osc8_matches_in_logical_line(term, cache, &logical_cells, &mut osc8_matches);

    // Scan plain-text URLs linearly with balanced delimiter & trailing punctuation trimming.
    let clipped_top = start_row == 0 && start_flags.wrap_continuation;
    let clipped_bottom = end_row + 1 >= rows && end_flags.wrap;
    let mut plain_matches = scan_plain_urls(&logical_cells, clipped_top, clipped_bottom);

    let mut all_matches = osc8_matches;
    all_matches.append(&mut plain_matches);

    let result = find_match_in_slice(&all_matches, col, row);
    cache.line = Some(CachedLogicalLine {
        tab_id: tab_id.to_string(),
        viewport_gen,
        logical_start_row: start_row,
        logical_end_row: end_row,
        matches: all_matches,
    });
    result
}

#[derive(Debug, Clone, Copy)]
struct LogicalCell {
    row: u16,
    col: u16,
    width: u16,
    ch: char,
    underlined: bool,
    has_hyperlink: bool,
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
    // Expand left along current row (and soft-wrapped previous rows up to MAX_SOFT_WRAP_ROWS).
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

    // Expand right along current row (and soft-wrapped next rows up to MAX_SOFT_WRAP_ROWS).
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

fn collect_osc8_matches_in_logical_line(
    term: &Terminal,
    cache: &mut LogicalLineCache,
    cells: &[LogicalCell],
    out: &mut Vec<ContentMatch>,
) {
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
        if is_safe_external_url(&uri) {
            let segments = build_cell_spans(&cells[start..i]);
            if !segments.is_empty() {
                out.push(ContentMatch {
                    action: ContentAction::OpenUrl {
                        url: uri,
                        is_explicit_underline: true,
                    },
                    segments,
                });
            }
        }
    }
}

fn scan_plain_urls(
    cells: &[LogicalCell],
    clipped_top: bool,
    clipped_bottom: bool,
) -> Vec<ContentMatch> {
    let mut out = Vec::new();
    let len = cells.len();
    let mut i = 0usize;

    while i < len {
        let Some(scheme_len) = match_scheme_at(cells, i) else {
            i += 1;
            continue;
        };
        if i > 0 && cells[i - 1].ch.is_ascii_alphanumeric() {
            i += 1;
            continue;
        }

        let mut end = i + scheme_len;
        while end < len && is_url_body_char(cells[end].ch) {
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

        let url: String = cells[i..end].iter().map(|c| c.ch).collect();
        if is_safe_external_url(&url) {
            let is_explicit_underline = cells[i..end].iter().all(|c| c.underlined);
            let segments = build_cell_spans(&cells[i..end]);
            if !segments.is_empty() {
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

    out
}

fn match_scheme_at(cells: &[LogicalCell], start: usize) -> Option<usize> {
    for prefix in ["https://", "http://", "mailto:"] {
        let plen = prefix.len();
        if start + plen <= cells.len()
            && prefix
                .bytes()
                .enumerate()
                .all(|(k, b)| cells[start + k].ch.is_ascii() && (cells[start + k].ch as u8).eq_ignore_ascii_case(&b))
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

fn count_pair(cells: &[LogicalCell], start: usize, end: usize, open: char, close: char) -> (usize, usize) {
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
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn is_valid_http_rest(rest: &str) -> bool {
    if rest.is_empty() {
        return false;
    }
    let host_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let authority = &rest[..host_end];
    if authority.is_empty() {
        return false;
    }
    // Strip optional userinfo (`user@host`).
    let host_port = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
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
