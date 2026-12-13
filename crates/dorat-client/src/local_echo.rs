//! Confirm-First Mosh-style optimistic local echo overlay for high-latency remote terminals.
//!
//! Pure client-side overlay per `TabReplica`: never mutates authoritative `libghostty-vt` state.
//!
//! Safety invariants:
//! - Starts in [`EchoMode::Probing`]; `Enter`, non-printable control keys, tab switches, and
//!   resets ALWAYS call [`LocalEchoState::reset_to_probing`].
//! - Transitions `Probing -> Active` ONLY after authoritative `PtyOutput` confirms that the
//!   probed grapheme echoed at the expected cell and advanced the cursor on the same row
//!   (guaranteeing zero password echo across `sudo`, `passwd`, `read -s`, nested `ssh`, and
//!   Windows ConPTY without relying on `cursor.password_input`).
//! - Wide CJK right-margin guard: never probes or predicts when `col + span >= cols`.
//! - 2 consecutive mispredictions trigger [`EchoMode::Suppressed`] for [`SUPPRESS_COOLDOWN`] (2s);
//!   unconfirmed predictions expire automatically after [`STALE_PREDICTION_TIMEOUT`] (1500ms).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use dorat_vt::{CellFlags, RenderFrame, UnderlineStyle};
use smallvec::SmallVec;

/// Idle duration without confirmed echo after which `Active` downgrades back to `Probing`.
pub const ACTIVE_IDLE_TTL: Duration = Duration::from_secs(10);
/// Maximum time an unconfirmed local prediction or probe may remain pending before expiring.
pub const STALE_PREDICTION_TIMEOUT: Duration = Duration::from_millis(1500);
/// Cooldown duration entered after 2 consecutive mispredictions.
pub const SUPPRESS_COOLDOWN: Duration = Duration::from_secs(2);

const MISPREDICT_SUPPRESS_THRESHOLD: u8 = 2;

/// Confirm-First adaptive local echo state machine mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoMode {
    /// Silent probe state: the next printable keypress is recorded as a hidden probe
    /// (NOT rendered locally) until authoritative `PtyOutput` confirms normal echo.
    Probing,
    /// Confirmed echo mode: printable keypresses render at 0 ms with dotted underline.
    Active,
    /// Backoff after consecutive mispredictions; transitions back to `Probing` on `Enter`
    /// / reset or after [`SUPPRESS_COOLDOWN`] (2s).
    Suppressed { until: Instant },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EchoProbe {
    row: u16,
    col: u16,
    grapheme: SmallVec<[char; 4]>,
    cell_span: u8,
    sent_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PredictedCell {
    grapheme: SmallVec<[char; 4]>,
    cell_span: u8,
    predicted_at: Instant,
}

/// Per-tab Confirm-First local echo predictor and `RenderFrame` overlay.
#[derive(Debug, Clone)]
pub struct LocalEchoState {
    mode: EchoMode,
    probe: Option<EchoProbe>,
    pending: VecDeque<PredictedCell>,
    anchor_row: u16,
    anchor_col: u16,
    last_confirmed_at: Option<Instant>,
    mispredict_streak: u8,
}

impl Default for LocalEchoState {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalEchoState {
    pub fn new() -> Self {
        Self {
            mode: EchoMode::Probing,
            probe: None,
            pending: VecDeque::new(),
            anchor_row: 0,
            anchor_col: 0,
            last_confirmed_at: None,
            mispredict_streak: 0,
        }
    }

    pub fn mode(&self) -> EchoMode {
        self.mode
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn has_probe(&self) -> bool {
        self.probe.is_some()
    }

    pub fn mispredict_streak(&self) -> u8 {
        self.mispredict_streak
    }

    /// Returns `true` when there is an active silent probe or unconfirmed predicted cells
    /// awaiting reconciliation against authoritative `PtyOutput`.
    pub fn needs_reconciliation(&self) -> bool {
        self.probe.is_some() || !self.pending.is_empty()
    }

    /// Unconditionally resets back to [`EchoMode::Probing`], clearing any pending predictions
    /// and in-flight probe. Returns `true` if visible predicted cells were cleared.
    pub fn reset_to_probing(&mut self) -> bool {
        let had_pending = !self.pending.is_empty();
        self.mode = EchoMode::Probing;
        self.probe = None;
        self.pending.clear();
        self.mispredict_streak = 0;
        had_pending
    }

    /// Clears only pending predictions & probe without altering `Suppressed` cooldown.
    /// Returns `true` if visible predicted cells were cleared.
    pub fn clear_pending_preserve_suppression(&mut self) -> bool {
        let had_pending = !self.pending.is_empty();
        self.probe = None;
        self.pending.clear();
        if self.mode == EchoMode::Active {
            self.mode = EchoMode::Probing;
        }
        had_pending
    }

    fn pending_span(&self) -> u16 {
        self.pending.iter().fold(0u16, |acc, p| {
            acc.saturating_add(u16::from(p.cell_span.max(1)))
        })
    }

    fn record_mispredict(&mut self, now: Instant) {
        self.probe = None;
        self.pending.clear();
        self.mispredict_streak = self.mispredict_streak.saturating_add(1);
        if self.mispredict_streak >= MISPREDICT_SUPPRESS_THRESHOLD {
            self.mode = EchoMode::Suppressed {
                until: now + SUPPRESS_COOLDOWN,
            };
        } else {
            self.mode = EchoMode::Probing;
        }
    }

    /// Handles a printable keystroke classified strictly from `KeyEncoder` output bytes.
    ///
    /// Returns `true` if the visible local echo overlay changed and the caller should redraw.
    pub fn on_printable(
        &mut self,
        grapheme: SmallVec<[char; 4]>,
        cell_span: u8,
        frame: &RenderFrame,
        now: Instant,
    ) -> bool {
        let span = cell_span.max(1);

        if let EchoMode::Suppressed { until } = self.mode {
            if now >= until {
                self.mode = EchoMode::Probing;
                self.mispredict_streak = 0;
            } else {
                return false;
            }
        }

        if self.mode == EchoMode::Active
            && self.pending.is_empty()
            && self
                .last_confirmed_at
                .is_some_and(|t| now.saturating_duration_since(t) >= ACTIVE_IDLE_TTL)
        {
            self.mode = EchoMode::Probing;
        }

        if !frame.cursor.visible
            || !frame.cursor.viewport_visible
            || frame.cursor.password_input
            || frame.cols == 0
            || usize::from(frame.cursor.row) >= frame.rows_data.len()
        {
            return self.clear_pending_preserve_suppression();
        }

        match self.mode {
            EchoMode::Suppressed { .. } => false,
            EchoMode::Probing => {
                // Keep silent while another probe is already in flight; never guess before confirmation.
                if self.probe.is_some() {
                    return false;
                }
                // Wide CJK / right-margin guard: never probe when `col + span >= cols`.
                if usize::from(frame.cursor.col) + usize::from(span) >= usize::from(frame.cols) {
                    return false;
                }
                self.probe = Some(EchoProbe {
                    row: frame.cursor.row,
                    col: frame.cursor.col,
                    grapheme,
                    cell_span: span,
                    sent_at: now,
                });
                // Never render locally while probing.
                false
            }
            EchoMode::Active => {
                let (target_row, target_col) = if self.pending.is_empty() {
                    (frame.cursor.row, frame.cursor.col)
                } else {
                    (
                        self.anchor_row,
                        self.anchor_col.saturating_add(self.pending_span()),
                    )
                };

                // Wide CJK / right-margin guard: never predict when `col + span >= cols`.
                if usize::from(target_row) >= frame.rows_data.len()
                    || usize::from(target_col) + usize::from(span) >= usize::from(frame.cols)
                {
                    return self.reset_to_probing();
                }

                if self.pending.is_empty() {
                    self.anchor_row = target_row;
                    self.anchor_col = target_col;
                }
                self.pending.push_back(PredictedCell {
                    grapheme,
                    cell_span: span,
                    predicted_at: now,
                });
                true
            }
        }
    }

    /// Handles a plain Backspace (`0x7F` / `0x08`).
    ///
    /// Pops only client-predicted pending cells (at 0 ms); never speculates across server-owned cells.
    /// Returns `true` if a predicted cell was popped and the caller should redraw.
    pub fn on_backspace(&mut self) -> bool {
        if self.pending.pop_back().is_some() {
            return true;
        }
        // Clear any in-flight silent probe so it cannot spuriously confirm after Backspace.
        self.probe = None;
        false
    }

    /// Reconciles active silent probes or pending predictions against an authoritative
    /// `RenderFrame` freshly updated after `vt_write`.
    ///
    /// Returns `true` if visible predicted overlay state changed.
    pub fn reconcile_with_frame(
        &mut self,
        frame: &RenderFrame,
        is_alt_screen: bool,
        now: Instant,
    ) -> bool {
        if let EchoMode::Suppressed { until } = self.mode {
            if now >= until {
                self.mode = EchoMode::Probing;
                self.mispredict_streak = 0;
            } else {
                self.probe = None;
                let had = !self.pending.is_empty();
                self.pending.clear();
                return had;
            }
        }

        if is_alt_screen
            || !frame.cursor.visible
            || !frame.cursor.viewport_visible
            || frame.cursor.password_input
        {
            return self.clear_pending_preserve_suppression();
        }

        match self.mode {
            EchoMode::Suppressed { .. } => false,
            EchoMode::Probing => {
                let Some(probe) = self.probe.take() else {
                    return false;
                };
                let expected_col = probe.col.saturating_add(u16::from(probe.cell_span));
                let matched = frame
                    .rows_data
                    .get(usize::from(probe.row))
                    .and_then(|r| r.cells.get(usize::from(probe.col)))
                    .is_some_and(|cell| {
                        cell.grapheme == probe.grapheme
                            && cell.cell_span.max(1) == probe.cell_span
                            && frame.cursor.row == probe.row
                            && frame.cursor.col >= expected_col
                    });
                if matched {
                    self.mode = EchoMode::Active;
                    self.last_confirmed_at = Some(now);
                }
                false
            }
            EchoMode::Active => {
                if self.pending.is_empty() {
                    return false;
                }
                let Some(row) = frame.rows_data.get(usize::from(self.anchor_row)) else {
                    self.record_mispredict(now);
                    return true;
                };
                if frame.cursor.row != self.anchor_row || frame.cursor.col < self.anchor_col {
                    self.record_mispredict(now);
                    return true;
                }

                let mut matched_any = false;
                while let Some(front) = self.pending.front() {
                    let span = front.cell_span.max(1);
                    let next_col = self.anchor_col.saturating_add(u16::from(span));
                    if frame.cursor.col == self.anchor_col {
                        // Authoritative output did not advance across this predicted cell yet.
                        break;
                    }
                    if frame.cursor.col < next_col {
                        // Partial advancement disagrees with expected wide cell span.
                        self.record_mispredict(now);
                        return true;
                    }
                    let cell_matches =
                        row.cells
                            .get(usize::from(self.anchor_col))
                            .is_some_and(|cell| {
                                cell.grapheme == front.grapheme && cell.cell_span.max(1) == span
                            });
                    if cell_matches {
                        self.pending.pop_front();
                        self.anchor_col = next_col;
                        self.mispredict_streak = 0;
                        self.last_confirmed_at = Some(now);
                        matched_any = true;
                    } else {
                        self.record_mispredict(now);
                        return true;
                    }
                }
                matched_any
            }
        }
    }

    /// Returns the earliest deadline at which an unconfirmed prediction or probe expires.
    pub fn expiry_deadline(&self) -> Option<Instant> {
        if let Some(front) = self.pending.front() {
            return Some(front.predicted_at + STALE_PREDICTION_TIMEOUT);
        }
        if let Some(probe) = &self.probe {
            return Some(probe.sent_at + STALE_PREDICTION_TIMEOUT);
        }
        None
    }

    /// Expires stale unconfirmed predictions/probes at `now`.
    /// Returns `true` if visible predicted cells were cleared and the caller should redraw.
    pub fn expire_if_due(&mut self, now: Instant) -> bool {
        if let Some(front) = self.pending.front()
            && now >= front.predicted_at + STALE_PREDICTION_TIMEOUT
        {
            self.record_mispredict(now);
            return true;
        }
        if let Some(probe) = &self.probe
            && now >= probe.sent_at + STALE_PREDICTION_TIMEOUT
        {
            self.probe = None;
        }
        false
    }

    /// Overlays pending local-echo predictions onto a cloned `RenderFrame` with dotted underlines.
    ///
    /// Pure visual overlay: never mutates the underlying authoritative `libghostty-vt` terminal.
    pub fn apply_to_render_frame(&self, frame: &mut RenderFrame) {
        if self.mode != EchoMode::Active || self.pending.is_empty() {
            return;
        }
        if !frame.cursor.visible || !frame.cursor.viewport_visible || frame.cursor.password_input {
            return;
        }
        let row_idx = usize::from(self.anchor_row);
        if row_idx >= frame.rows_data.len() || frame.cols == 0 {
            return;
        }

        let default_fg = frame.default_fg;
        let max_cols = usize::from(frame.cols);
        let row = &mut frame.rows_data[row_idx];
        let mut cur_col = usize::from(self.anchor_col);
        let mut applied_any = false;

        for pred in &self.pending {
            let span = usize::from(pred.cell_span.max(1));
            if cur_col + span >= max_cols || cur_col + span > row.cells.len() {
                break;
            }
            {
                let cell = &mut row.cells[cur_col];
                cell.grapheme = pred.grapheme.clone();
                cell.cell_span = pred.cell_span.max(1);
                cell.fg = default_fg;
                cell.underline_color = None;
                cell.flags = CellFlags {
                    underline: UnderlineStyle::Dotted,
                    ..CellFlags::default()
                };
            }
            if span == 2
                && let Some(tail) = row.cells.get_mut(cur_col + 1)
            {
                tail.grapheme.clear();
                tail.cell_span = 0;
                tail.fg = default_fg;
                tail.underline_color = None;
                tail.flags = CellFlags::default();
            }
            cur_col += span;
            applied_any = true;
        }

        if applied_any {
            if let Some(after) = row.cells.get_mut(cur_col)
                && after.cell_span == 0
            {
                after.grapheme.clear();
                after.cell_span = 1;
                after.flags = CellFlags::default();
            }
            row.dirty = true;
            frame.cursor.row = self.anchor_row;
            frame.cursor.col = (cur_col as u16).min(frame.cols.saturating_sub(1));
            frame.cursor.wide_tail = false;
        }
    }
}

/// Classifies a UTF-8 key text slice as a single predictable printable grapheme and its
/// expected terminal column span (`1` for narrow, `2` for wide CJK/fullwidth).
///
/// Rejects empty strings, control characters (`\r`, `\n`, `\t`, `\x1b`, `\x7f`, etc.),
/// and multi-grapheme strings.
pub fn classify_printable_grapheme(utf8: &str) -> Option<(SmallVec<[char; 4]>, u8)> {
    if utf8.is_empty() {
        return None;
    }
    let mut chars = utf8.chars();
    let first = chars.next()?;
    if first.is_control() {
        return None;
    }
    let mut grapheme = SmallVec::<[char; 4]>::new();
    grapheme.push(first);
    for extra in chars {
        if extra.is_control() || !is_combining_mark(extra) || grapheme.len() >= 4 {
            return None;
        }
        grapheme.push(extra);
    }
    let span = if is_wide_terminal_char(first) { 2 } else { 1 };
    Some((grapheme, span))
}

fn is_combining_mark(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
    )
}

fn is_wide_terminal_char(ch: char) -> bool {
    let cp = ch as u32;
    if cp == 0x303F {
        return false;
    }
    matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    )
}
