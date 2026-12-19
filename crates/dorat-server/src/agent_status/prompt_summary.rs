use super::manifest::is_horizontal_rule;

/// Maximum number of trailing stripped screen lines inspected for a prompt summary.
pub const PROMPT_SUMMARY_WINDOW_ROWS: usize = 24;
/// Maximum number of lines scanned upward from the last selectable row for a heading fallback.
pub const PROMPT_SUMMARY_HEADING_ROWS: usize = 10;
/// Hard upper bound on summary character length (word-boundary truncated with `'…'`).
pub const PROMPT_SUMMARY_MAX_CHARS: usize = 140;
/// Minimum non-empty summary length (shorter fragments are treated as noise).
pub const PROMPT_SUMMARY_MIN_CHARS: usize = 4;
/// Maximum adjacent soft-wrapped lines joined above a trailing `'?'` / `'？'` line.
pub const PROMPT_SUMMARY_MAX_JOINED_ROWS: usize = 2;
/// Minimum fraction of `cols` a preceding row must fill to be considered soft-wrapped.
pub const PROMPT_SUMMARY_WRAP_WIDTH_FRACTION: f64 = 0.6;

/// Collapses runs of whitespace into single ASCII spaces and trims leading/trailing whitespace.
pub fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extracts a concise (`<= 140` chars) question or dialog heading from already-border-peeled
/// screen lines when an agent is blocked waiting for user input.
///
/// `cols == 0` disables soft-wrap joining across adjacent lines.
pub fn extract_prompt_summary(stripped_lines: &[&str], cols: usize) -> Option<String> {
    if stripped_lines.is_empty() {
        return None;
    }
    let start = stripped_lines.len().saturating_sub(PROMPT_SUMMARY_WINDOW_ROWS);
    let window = &stripped_lines[start..];

    // 1. Question-first: scan upward from the bottom for the most recent prose line ending with '?' / '？'.
    for index in (0..window.len()).rev() {
        if let Some(content) = content_text(window[index])
            && (content.ends_with('?') || content.ends_with('？'))
        {
            let joined = joining_wrap(index, window, content, cols);
            return present(&joined);
        }
    }

    // 2. Option heading fallback: scan upward above the last selectable choice until a rule.
    heading_above(window).and_then(|h| present(&h))
}

/// Extracts a concise (`<= 140` chars) prompt summary for interactive CLI task prompts
/// (e.g. `[sudo] password for alice:`, `Enter passphrase for key ...:`).
pub fn extract_task_prompt_summary(bottom_line: &str) -> Option<String> {
    let text = unboxed(bottom_line);
    present(text)
}

fn heading_above(window: &[&str]) -> Option<String> {
    let anchor = window.iter().rposition(|line| is_selectable_row(line))?;
    let mut heading: Option<String> = None;
    let mut scanned = 0usize;
    let mut cursor = anchor;
    while cursor > 0 && scanned < PROMPT_SUMMARY_HEADING_ROWS {
        cursor -= 1;
        if is_rule(window[cursor]) {
            break;
        }
        if let Some(content) = content_text(window[cursor]) {
            heading = Some(content.to_string());
        }
        scanned += 1;
    }
    heading
}

fn joining_wrap(index: usize, window: &[&str], tail: &str, cols: usize) -> String {
    if cols == 0 {
        return tail.to_string();
    }
    let wrap_width = (cols as f64) * PROMPT_SUMMARY_WRAP_WIDTH_FRACTION;
    let mut parts: Vec<&str> = vec![tail];
    let mut cursor = index;
    let mut joined = 0usize;
    while cursor > 0 && joined < PROMPT_SUMMARY_MAX_JOINED_ROWS {
        cursor -= 1;
        let Some(previous) = content_text(window[cursor]) else {
            break;
        };
        if (super::manifest::str_display_width(previous) as f64) < wrap_width {
            break;
        }
        if previous
            .chars()
            .last()
            .is_some_and(|ch| matches!(ch, '.' | '?' | '!' | ':' | '。' | '？' | '！' | '：'))
        {
            break;
        }
        parts.push(previous);
        joined += 1;
    }
    parts.reverse();
    parts.join(" ")
}

fn present(text: &str) -> Option<String> {
    let collapsed = collapse_whitespace(text);
    let char_count = collapsed.chars().count();
    if char_count < PROMPT_SUMMARY_MIN_CHARS {
        return None;
    }
    if char_count <= PROMPT_SUMMARY_MAX_CHARS {
        return Some(collapsed);
    }

    let cutoff_byte = collapsed
        .char_indices()
        .nth(PROMPT_SUMMARY_MAX_CHARS)
        .map_or(collapsed.len(), |(idx, _)| idx);
    let clipped = &collapsed[..cutoff_byte];
    if let Some(space_byte) = clipped.rfind(' ') {
        let space_chars = clipped[..space_byte].chars().count();
        if space_chars > PROMPT_SUMMARY_MAX_CHARS / 2 {
            let mut out = clipped[..space_byte].to_string();
            out.push('…');
            return Some(out);
        }
    }
    let mut out = clipped.to_string();
    out.push('…');
    Some(out)
}

fn content_text(line: &str) -> Option<&str> {
    let text = unboxed(line);
    if text.is_empty()
        || is_rule(line)
        || is_selectable_row(line)
        || is_marker_row(text)
        || is_key_hint_row(text)
        || is_counter_row(text)
    {
        return None;
    }
    Some(text)
}

fn is_box_glyph(ch: char) -> bool {
    matches!(ch, '│' | '┃' | '▌' | '┆' | '┊' | '|')
}

fn unboxed(line: &str) -> &str {
    line.trim_matches(|ch: char| ch == ' ' || ch == '\t' || is_box_glyph(ch))
}

fn is_rule_glyph(ch: char) -> bool {
    matches!(
        ch,
        '─' | '━'
            | '│'
            | '┃'
            | '┄'
            | '┅'
            | '┆'
            | '┈'
            | '┉'
            | '┊'
            | '┌'
            | '┐'
            | '└'
            | '┘'
            | '├'
            | '┤'
            | '┬'
            | '┴'
            | '┼'
            | '╭'
            | '╮'
            | '╰'
            | '╯'
            | '═'
            | '║'
            | '╔'
            | '╗'
            | '╚'
            | '╝'
            | '╠'
            | '╣'
            | '╦'
            | '╩'
            | '╬'
            | '▀'
            | '▄'
            | '▁'
            | '▔'
            | '▏'
            | '▕'
            | '_'
            | '-'
            | '='
    )
}

fn is_rule(line: &str) -> bool {
    if is_horizontal_rule(line) {
        return true;
    }
    let trimmed = line.trim();
    trimmed.chars().count() >= 3 && trimmed.chars().all(|ch| is_rule_glyph(ch) || ch == ' ')
}

fn is_marker_row(text: &str) -> bool {
    let Some(first) = text.chars().next() else {
        return true;
    };
    matches!(
        first,
        '❯' | '›'
            | '>'
            | '⏵'
            | '⏺'
            | '»'
            | '▶'
            | '·'
            | '•'
            | '◦'
            | '○'
            | '◯'
            | '●'
            | '■'
            | '✗'
            | '✓'
            | '☐'
            | '□'
            | '✢'
            | '✳'
            | '✶'
            | '✻'
            | '✽'
            | '⠋'
            | '⠙'
            | '⠹'
            | '⠸'
            | '⠼'
            | '⠴'
            | '⠦'
            | '⠧'
            | '⠇'
            | '⠏'
    )
}

fn is_selector_glyph(ch: char) -> bool {
    matches!(ch, '❯' | '›' | '>' | '»' | '▶' | '*')
}

fn is_selectable_row(line: &str) -> bool {
    let rest = unboxed(line);
    if rest.is_empty() {
        return false;
    }
    let mut chars = rest.chars();
    if let Some(first) = chars.next()
        && is_selector_glyph(first)
    {
        let after = chars.as_str().trim_start_matches(' ');
        // A bare prompt marker (`❯ `) is an empty composer line, not a selectable choice.
        return !after.is_empty();
    }

    let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 || digit_len > 2 {
        return false;
    }
    let after = &rest[digit_len..];
    let Some(sep) = after.as_bytes().first().copied() else {
        return false;
    };
    if sep != b'.' && sep != b')' {
        return false;
    }
    after.as_bytes().get(1) == Some(&b' ')
}

const HINT_NEEDLES: &[&str] = &[
    "esc to",
    "enter to",
    "tab to",
    "space to",
    "ctrl+",
    "ctrl-",
    "shift+",
    "to cancel",
    "to submit",
    "to interrupt",
    "to skip",
    "for shortcuts",
    "↑/↓",
    "←/→",
    "↑↓",
];

fn is_key_hint_row(text: &str) -> bool {
    let lower = text.to_lowercase();
    HINT_NEEDLES.iter().any(|needle| lower.contains(needle))
}

fn is_counter_row(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("tokens") && (lower.contains('↓') || lower.contains('↑'))
}
