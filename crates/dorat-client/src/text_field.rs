//! Self-drawn single-line UTF-8 text input state supporting cursor movement,
//! Shift selection, `Cmd/Ctrl+A/C/V/X`, horizontal scrolling, IME preedit
//! composition, password masking + reveal toggle, and validation errors.

use std::fmt;

use dorat_core::keybindings::{KeyCode, KeyMods};

/// Result returned by [`TextFieldState::handle_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextFieldKeyResult {
    /// Key was not a control/navigation shortcut for this field.
    Ignored,
    /// Field state changed (cursor, selection, text, or preedit).
    Handled,
    /// User pressed `Enter` to submit the field / form.
    Submit,
    /// User pressed `Escape` (with no active preedit) to cancel.
    Cancel,
    /// User pressed `Cmd/Ctrl+C` or `Cmd/Ctrl+X`; caller should place text on clipboard.
    Copy(String),
    /// User pressed `Cmd/Ctrl+V`; caller should deliver clipboard via `paste`.
    RequestPaste,
}

/// Complete state of an editable self-drawn single-line text field.
#[derive(Clone, PartialEq)]
pub struct TextFieldState {
    pub text: String,
    /// Cursor position measured in Unicode scalar values (`0..=text.chars().count()`).
    pub cursor: usize,
    /// Optional selection anchor in Unicode scalar values.
    pub selection_anchor: Option<usize>,
    /// Horizontal scroll offset in logical points (`>= 0.0`).
    pub scroll_x: f32,
    /// Active IME marked/preedit composition string (not committed to `text` yet).
    pub preedit: String,
    /// When `true`, displays `'•'` characters unless `reveal_password == true`.
    pub password: bool,
    /// Optional substring marker (e.g. `"#token="`) after which characters are masked with
    /// `'•'` unless `reveal_password == true`.
    pub mask_after_marker: Option<&'static str>,
    /// Allows toggling plaintext display for a password or partially masked field.
    pub reveal_password: bool,
    /// Faint placeholder displayed when `text` and `preedit` are both empty.
    pub placeholder: String,
    /// Optional inline validation error displayed beneath or alongside the field.
    pub error: Option<String>,
}

/// Custom `Debug` redacts secret/password field contents so passwords never leak into
/// logs, panic traces, or diagnostic dumps even when revealed in the UI.
impl fmt::Debug for TextFieldState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut ds = f.debug_struct("TextFieldState");
        if self.password || self.mask_after_marker.is_some() {
            ds.field("text", &"[REDACTED]");
            ds.field(
                "preedit",
                &if self.preedit.is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            );
        } else {
            ds.field("text", &self.text);
            ds.field("preedit", &self.preedit);
        }
        ds.field("cursor", &self.cursor)
            .field("selection_anchor", &self.selection_anchor)
            .field("scroll_x", &self.scroll_x)
            .field("password", &self.password)
            .field("mask_after_marker", &self.mask_after_marker)
            .field("reveal_password", &self.reveal_password)
            .field("placeholder", &self.placeholder)
            .field("error", &self.error)
            .finish()
    }
}

impl Default for TextFieldState {
    fn default() -> Self {
        Self::new("")
    }
}

impl TextFieldState {
    pub fn new(initial: impl Into<String>) -> Self {
        let text = sanitize_single_line(&initial.into());
        let cursor = text.chars().count();
        Self {
            text,
            cursor,
            selection_anchor: None,
            scroll_x: 0.0,
            preedit: String::new(),
            password: false,
            mask_after_marker: None,
            reveal_password: false,
            placeholder: String::new(),
            error: None,
        }
    }

    pub fn with_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    pub fn with_password(mut self, password: bool) -> Self {
        self.password = password;
        self
    }

    pub fn with_mask_after_marker(mut self, marker: &'static str) -> Self {
        self.mask_after_marker = Some(marker);
        self
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn is_masked(&self) -> bool {
        if self.reveal_password {
            return false;
        }
        if self.password {
            return true;
        }
        if let Some(marker) = self.mask_after_marker {
            return self.text.contains(marker);
        }
        false
    }

    pub fn toggle_reveal(&mut self) {
        if self.password || self.mask_after_marker.is_some() {
            self.reveal_password = !self.reveal_password;
        }
    }

    pub fn set_text(&mut self, value: impl Into<String>) {
        self.text = sanitize_single_line(&value.into());
        self.cursor = self.char_len();
        self.selection_anchor = None;
        self.preedit.clear();
        self.scroll_x = 0.0;
        self.error = None;
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    pub fn select_all(&mut self) {
        self.preedit.clear();
        let len = self.char_len();
        if len > 0 {
            self.selection_anchor = Some(0);
            self.cursor = len;
        } else {
            self.selection_anchor = None;
            self.cursor = 0;
        }
    }

    pub fn clear_selection(&mut self) {
        self.selection_anchor = None;
    }

    /// Returns sorted `(start_char, end_char)` if a non-empty selection exists.
    pub fn selection_range(&self) -> Option<(usize, usize)> {
        let anchor = self.selection_anchor?;
        let len = self.char_len();
        let a = anchor.min(len);
        let b = self.cursor.min(len);
        if a == b {
            None
        } else if a < b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    /// Returns the raw selected substring (regardless of masking).
    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selection_range()?;
        let start_byte = char_to_byte_idx(&self.text, start);
        let end_byte = char_to_byte_idx(&self.text, end);
        Some(self.text[start_byte..end_byte].to_string())
    }

    /// Returns the string shown on screen (masked with `'•'` when `password` or after
    /// `mask_after_marker` unless `reveal_password == true`).
    pub fn display_text(&self) -> String {
        if self.reveal_password {
            return self.text.clone();
        }
        if self.password {
            return "\u{2022}".repeat(self.char_len());
        }
        if let Some(marker) = self.mask_after_marker
            && let Some(pos) = self.text.find(marker)
        {
            let prefix_end = pos + marker.len();
            let prefix = &self.text[..prefix_end];
            let suffix = &self.text[prefix_end..];
            let masked_chars = suffix.chars().count();
            let mut out =
                String::with_capacity(prefix.len() + masked_chars * '\u{2022}'.len_utf8());
            out.push_str(prefix);
            for _ in 0..masked_chars {
                out.push('\u{2022}');
            }
            return out;
        }
        self.text.clone()
    }

    /// Returns `(display_string_with_preedit, preedit_start_char, preedit_end_char)`.
    pub fn display_with_preedit(&self) -> (String, usize, usize) {
        let base = self.display_text();
        let cursor = self.cursor.min(self.char_len());
        if self.preedit.is_empty() {
            return (base, cursor, cursor);
        }
        let byte_pos = char_to_byte_idx(&base, cursor);
        let preedit_chars = self.preedit.chars().count();
        let mask_preedit = if self.reveal_password {
            false
        } else if self.password {
            true
        } else if let Some(marker) = self.mask_after_marker
            && let Some(pos) = self.text.find(marker)
        {
            let marker_end_chars = self.text[..pos + marker.len()].chars().count();
            cursor >= marker_end_chars
        } else {
            false
        };
        let preedit_display: std::borrow::Cow<'_, str> = if mask_preedit {
            std::borrow::Cow::Owned("\u{2022}".repeat(preedit_chars))
        } else {
            std::borrow::Cow::Borrowed(self.preedit.as_str())
        };
        let mut out = String::with_capacity(base.len() + preedit_display.len());
        out.push_str(&base[..byte_pos]);
        out.push_str(&preedit_display);
        out.push_str(&base[byte_pos..]);
        (out, cursor, cursor + preedit_chars)
    }

    pub fn has_preedit(&self) -> bool {
        !self.preedit.is_empty()
    }

    /// Updates IME preedit text without mutating committed `text`.
    pub fn set_preedit(&mut self, preedit: &str) {
        self.preedit = sanitize_single_line(preedit);
        self.error = None;
    }

    /// Cancels active IME preedit, leaving committed `text` untouched.
    pub fn clear_preedit(&mut self) -> bool {
        if self.preedit.is_empty() {
            false
        } else {
            self.preedit.clear();
            true
        }
    }

    /// Commits text (from keyboard or IME), clearing any active preedit and replacing selection.
    pub fn commit_text(&mut self, text: &str) {
        self.preedit.clear();
        let clean = sanitize_single_line(text);
        if clean.is_empty() {
            return;
        }
        self.delete_selection();
        let cursor = self.cursor.min(self.char_len());
        let byte_idx = char_to_byte_idx(&self.text, cursor);
        self.text.insert_str(byte_idx, &clean);
        self.cursor = cursor + clean.chars().count();
        self.selection_anchor = None;
        self.error = None;
    }

    /// Pastes clipboard text into the field (sanitized to single line).
    pub fn paste(&mut self, text: &str) -> bool {
        self.preedit.clear();
        let clean = sanitize_single_line(text);
        let deleted = self.delete_selection();
        if clean.is_empty() {
            return deleted;
        }
        let cursor = self.cursor.min(self.char_len());
        let byte_idx = char_to_byte_idx(&self.text, cursor);
        self.text.insert_str(byte_idx, &clean);
        self.cursor = cursor + clean.chars().count();
        self.selection_anchor = None;
        self.error = None;
        true
    }

    /// Copies the active selection (returns `None` when password-masked to protect secrets).
    pub fn copy(&self) -> Option<String> {
        if self.is_masked() {
            return None;
        }
        self.selected_text()
    }

    /// Cuts the active selection (returns `None` without modifying text when password-masked).
    pub fn cut(&mut self) -> Option<String> {
        if self.is_masked() {
            return None;
        }
        let selected = self.selected_text()?;
        self.delete_selection();
        self.error = None;
        Some(selected)
    }

    /// Deletes the active selection if any, placing cursor at the start of the deleted range.
    pub fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection_range() else {
            self.selection_anchor = None;
            return false;
        };
        let start_byte = char_to_byte_idx(&self.text, start);
        let end_byte = char_to_byte_idx(&self.text, end);
        self.text.replace_range(start_byte..end_byte, "");
        self.cursor = start;
        self.selection_anchor = None;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if !self.preedit.is_empty() {
            self.preedit.pop();
            return true;
        }
        if self.delete_selection() {
            self.error = None;
            return true;
        }
        let cursor = self.cursor.min(self.char_len());
        if cursor == 0 {
            return false;
        }
        let prev_byte = char_to_byte_idx(&self.text, cursor - 1);
        let cur_byte = char_to_byte_idx(&self.text, cursor);
        self.text.replace_range(prev_byte..cur_byte, "");
        self.cursor = cursor - 1;
        self.error = None;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if !self.preedit.is_empty() {
            self.preedit.clear();
            return true;
        }
        if self.delete_selection() {
            self.error = None;
            return true;
        }
        let len = self.char_len();
        let cursor = self.cursor.min(len);
        if cursor >= len {
            return false;
        }
        let cur_byte = char_to_byte_idx(&self.text, cursor);
        let next_byte = char_to_byte_idx(&self.text, cursor + 1);
        self.text.replace_range(cur_byte..next_byte, "");
        self.error = None;
        true
    }

    pub fn move_left(&mut self, select: bool) {
        self.preedit.clear();
        let len = self.char_len();
        self.cursor = self.cursor.min(len);
        if select {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor);
            }
            self.cursor = self.cursor.saturating_sub(1);
        } else if let Some((start, _)) = self.selection_range() {
            self.cursor = start;
            self.selection_anchor = None;
        } else {
            self.cursor = self.cursor.saturating_sub(1);
            self.selection_anchor = None;
        }
    }

    pub fn move_right(&mut self, select: bool) {
        self.preedit.clear();
        let len = self.char_len();
        self.cursor = self.cursor.min(len);
        if select {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor);
            }
            self.cursor = (self.cursor + 1).min(len);
        } else if let Some((_, end)) = self.selection_range() {
            self.cursor = end;
            self.selection_anchor = None;
        } else {
            self.cursor = (self.cursor + 1).min(len);
            self.selection_anchor = None;
        }
    }

    pub fn move_home(&mut self, select: bool) {
        self.preedit.clear();
        if select {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor.min(self.char_len()));
            }
        } else {
            self.selection_anchor = None;
        }
        self.cursor = 0;
    }

    pub fn move_end(&mut self, select: bool) {
        self.preedit.clear();
        let len = self.char_len();
        if select {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor.min(len));
            }
        } else {
            self.selection_anchor = None;
        }
        self.cursor = len;
    }

    /// Updates `scroll_x` so the caret (including active preedit) remains visible
    /// inside an inner width of `visible_w` logical points.
    pub fn ensure_cursor_visible(&mut self, visible_w: f32, char_advance: f32) {
        self.ensure_cursor_visible_with(visible_w, char_advance, |s, n| {
            measure_prefix_width(s, n, char_advance)
        });
    }

    /// Updates `scroll_x` using a font-aware prefix measurer (`(text, char_count) -> width_pt`)
    /// so horizontal scrolling stays exact for both monospace and proportional UI fonts.
    pub fn ensure_cursor_visible_with(
        &mut self,
        visible_w: f32,
        char_advance: f32,
        measure_prefix: impl Fn(&str, usize) -> f32,
    ) {
        if !visible_w.is_finite()
            || visible_w <= 4.0
            || !char_advance.is_finite()
            || char_advance <= 0.0
        {
            self.scroll_x = 0.0;
            return;
        }
        let (display, _, preedit_end) = self.display_with_preedit();
        let total_chars = display.chars().count();
        let cursor_px = measure_prefix(&display, preedit_end);
        let total_px = measure_prefix(&display, total_chars);
        let pad = (char_advance * 1.5).min(visible_w * 0.25);

        if total_px <= visible_w {
            self.scroll_x = 0.0;
            return;
        }
        if cursor_px < self.scroll_x + pad {
            self.scroll_x = (cursor_px - pad).max(0.0);
        } else if cursor_px > self.scroll_x + visible_w - pad {
            self.scroll_x = (cursor_px - (visible_w - pad)).max(0.0);
        }
        let max_scroll = (total_px - visible_w + pad).max(0.0);
        self.scroll_x = self.scroll_x.clamp(0.0, max_scroll);
    }

    /// Computes horizontal scroll offset for read-only rendering without mutating `self`.
    pub fn effective_scroll_x(&self, visible_w: f32, char_advance: f32) -> f32 {
        let mut copy = self.clone();
        copy.ensure_cursor_visible(visible_w, char_advance);
        copy.scroll_x
    }

    /// Font-aware read-only horizontal scroll offset for rendering without mutating `self`.
    pub fn effective_scroll_x_with(
        &self,
        visible_w: f32,
        char_advance: f32,
        measure_prefix: impl Fn(&str, usize) -> f32,
    ) -> f32 {
        let mut copy = self.clone();
        copy.ensure_cursor_visible_with(visible_w, char_advance, measure_prefix);
        copy.scroll_x
    }

    /// Handles navigation, editing, and clipboard shortcuts (`Cmd/Ctrl+A/C/V/X`).
    ///
    /// Note: printable text insertion arrives through [`Self::commit_text`] (from
    /// `insertText:` / `WM_CHAR`) so IME and international layouts are never double-typed.
    pub fn handle_key(
        &mut self,
        mods: KeyMods,
        key: KeyCode,
        is_macos: bool,
    ) -> TextFieldKeyResult {
        let primary = if is_macos {
            mods.super_key && !mods.ctrl && !mods.alt
        } else {
            mods.ctrl && !mods.super_key && !mods.alt && !mods.shift
        };

        if primary {
            match key {
                KeyCode::Char('a') => {
                    self.select_all();
                    return TextFieldKeyResult::Handled;
                }
                KeyCode::Char('c') => {
                    return match self.copy() {
                        Some(text) => TextFieldKeyResult::Copy(text),
                        None => TextFieldKeyResult::Handled,
                    };
                }
                KeyCode::Char('x') => {
                    return match self.cut() {
                        Some(text) => TextFieldKeyResult::Copy(text),
                        None => TextFieldKeyResult::Handled,
                    };
                }
                KeyCode::Char('v') => {
                    return TextFieldKeyResult::RequestPaste;
                }
                KeyCode::ArrowLeft if is_macos => {
                    self.move_home(mods.shift);
                    return TextFieldKeyResult::Handled;
                }
                KeyCode::ArrowRight if is_macos => {
                    self.move_end(mods.shift);
                    return TextFieldKeyResult::Handled;
                }
                _ => {}
            }
        }

        match key {
            KeyCode::Enter => {
                self.preedit.clear();
                TextFieldKeyResult::Submit
            }
            KeyCode::Escape => {
                if self.clear_preedit() {
                    TextFieldKeyResult::Handled
                } else {
                    TextFieldKeyResult::Cancel
                }
            }
            KeyCode::Backspace => {
                self.backspace();
                TextFieldKeyResult::Handled
            }
            KeyCode::Delete => {
                self.delete_forward();
                TextFieldKeyResult::Handled
            }
            KeyCode::ArrowLeft => {
                self.move_left(mods.shift);
                TextFieldKeyResult::Handled
            }
            KeyCode::ArrowRight => {
                self.move_right(mods.shift);
                TextFieldKeyResult::Handled
            }
            KeyCode::Home => {
                self.move_home(mods.shift);
                TextFieldKeyResult::Handled
            }
            KeyCode::End => {
                self.move_end(mods.shift);
                TextFieldKeyResult::Handled
            }
            _ => TextFieldKeyResult::Ignored,
        }
    }
}

pub(crate) fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    if char_idx == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

pub(crate) fn is_wide_ui_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE6F
            | 0xFF00..=0xFF60
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    )
}

pub(crate) fn measure_prefix_width(s: &str, char_count: usize, char_advance: f32) -> f32 {
    let mut w = 0.0_f32;
    for ch in s.chars().take(char_count) {
        w += char_advance * if is_wide_ui_char(ch) { 2.0 } else { 1.0 };
    }
    w
}

fn sanitize_single_line(input: &str) -> String {
    input
        .chars()
        .filter(|&c| c >= ' ' && c != '\x7f')
        .collect()
}
