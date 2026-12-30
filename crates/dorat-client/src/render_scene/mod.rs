//! Shared GPU scene builder turning `dorat_vt::RenderFrame` + `ChromeLayout` into
//! platform-independent quad, glyph, icon, and hardware-scissored `OverlayLayer`
//! primitives consumed by macOS Metal and Windows D3D11.

mod chrome_emit;
mod overlay_emit;
mod terminal_grid;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use dorat_core::Rgb;
use dorat_core::config::{CursorBlinkMode, DEFAULT_MINIMUM_CONTRAST, DEFAULT_UI_FONT_SIZE};
use dorat_core::grid::{MIN_COLS, MIN_ROWS, ViewportTransform};
use dorat_core::icons::{
    STATUS_FRAMES_PER_STATE, status_icon_frame_index, tab_status_icon_frame_index,
};
use dorat_core::power::PowerTier;
use dorat_core::theme::{ChromePalette, GhosttyTheme};
use dorat_core::workspace::{TabAgentStatus, TabStatusIcon};
use dorat_vt::RenderFrame;
use smallvec::SmallVec;

use crate::chrome::{ChromeLayout, RectF, UiMetrics};
use crate::content_processor::CellSpan;
use crate::text_field::is_wide_ui_char;

use chrome_emit::emit_chrome;
use overlay_emit::{emit_context_menu, emit_modal, emit_text_field};
use terminal_grid::emit_terminal_grid;
#[cfg(test)]
use dorat_vt::CursorStyle;

/// Animation frame step (ms) for fast status states (`Working | Done | Error | Blocked`, 8 FPS).
pub const STATUS_ANIM_FAST_STEP_MS: u64 = 125;

/// Animation frame step (ms) for `Idle` status state (`zzz` thought bubble, 4 FPS).
pub const STATUS_ANIM_IDLE_STEP_MS: u64 = 250;

/// Half-period (ms) for classic square-wave cursor blink (600ms on / 600ms off).
pub const CURSOR_BLINK_HALF_PERIOD_MS: u64 = 600;

/// Full cycle period (ms) for smooth cosine breathing cursor animation (1.6s).
pub const CURSOR_BREATHING_PERIOD_MS: u64 = 1_600;

/// Minimum opacity floor for breathing cursor animation at the trough of the cosine wave.
pub const CURSOR_BREATHING_MIN_ALPHA: f32 = 0.20;

/// Computes the cursor opacity (`0.0..=1.0`) for `mode` under `power_tier` at `elapsed_ms`
/// since the last blink/typing reset epoch.
///
/// - [`CursorBlinkMode::Off`]: always `1.0`.
/// - [`CursorBlinkMode::Blink`], or [`CursorBlinkMode::Breathing`] on [`PowerTier::Saver`]:
///   classic 600ms on / 600ms off square wave (`1.0` / `0.0`).
/// - [`CursorBlinkMode::Breathing`] on `Full` / `Reduced`: smooth cosine wave in
///   `[CURSOR_BREATHING_MIN_ALPHA, 1.0]` over [`CURSOR_BREATHING_PERIOD_MS`] (1600ms),
///   starting at `1.0` when `elapsed_ms == 0` and hitting `0.20` at `800ms`.
#[inline]
pub fn cursor_alpha_at(mode: CursorBlinkMode, power_tier: PowerTier, elapsed_ms: u64) -> f32 {
    match mode {
        CursorBlinkMode::Off => 1.0,
        CursorBlinkMode::Blink => {
            if (elapsed_ms / CURSOR_BLINK_HALF_PERIOD_MS).is_multiple_of(2) {
                1.0
            } else {
                0.0
            }
        }
        CursorBlinkMode::Breathing => {
            if power_tier.targets().downgrade_breathing_to_blink {
                if (elapsed_ms / CURSOR_BLINK_HALF_PERIOD_MS).is_multiple_of(2) {
                    1.0
                } else {
                    0.0
                }
            } else {
                let phase = (elapsed_ms % CURSOR_BREATHING_PERIOD_MS) as f32
                    / CURSOR_BREATHING_PERIOD_MS as f32;
                let t = 0.5 * (1.0 + (phase * std::f32::consts::TAU).cos());
                CURSOR_BREATHING_MIN_ALPHA + (1.0 - CURSOR_BREATHING_MIN_ALPHA) * t
            }
        }
    }
}

/// Returns the timer step interval (ms) for cursor blink/breathing under `power_tier`,
/// or `None` when blinking is disabled.
#[inline]
pub const fn effective_cursor_step_ms(
    mode: CursorBlinkMode,
    power_tier: PowerTier,
) -> Option<u64> {
    match mode {
        CursorBlinkMode::Off => None,
        CursorBlinkMode::Blink => Some(CURSOR_BLINK_HALF_PERIOD_MS),
        CursorBlinkMode::Breathing => Some(power_tier.targets().cursor_breathing_step_ms),
    }
}

/// Returns the per-frame step duration (ms) for a [`TabAgentStatus`], or `None` when static/hidden.
#[inline]
pub const fn status_anim_step_ms(status: TabAgentStatus) -> Option<u64> {
    match status {
        TabAgentStatus::None => None,
        TabAgentStatus::Idle => Some(STATUS_ANIM_IDLE_STEP_MS),
        TabAgentStatus::Working
        | TabAgentStatus::Done
        | TabAgentStatus::Error
        | TabAgentStatus::Blocked => Some(STATUS_ANIM_FAST_STEP_MS),
    }
}

/// Computes the `0..40` status atlas frame index for `status` at `elapsed_ms` since animation epoch.
#[inline]
pub const fn status_anim_frame_at_elapsed(status: TabAgentStatus, elapsed_ms: u64) -> Option<u8> {
    let Some(step_ms) = status_anim_step_ms(status) else {
        return None;
    };
    let frame = ((elapsed_ms / step_ms) % (STATUS_FRAMES_PER_STATE as u64)) as u8;
    status_icon_frame_index(status, frame)
}

/// Returns the per-frame step duration (ms) for a resolved [`TabStatusIcon`], or `None` when static.
#[inline]
pub const fn tab_status_anim_step_ms(icon: TabStatusIcon) -> Option<u64> {
    tab_status_anim_step_ms_scaled(icon, 1)
}

/// Returns the per-frame step duration (ms) for a resolved [`TabStatusIcon`] scaled by `scale`
/// (clamped to `>= 1`, e.g. `2` under [`PowerTier::Saver`]), or `None` when static.
#[inline]
pub const fn tab_status_anim_step_ms_scaled(icon: TabStatusIcon, scale: u64) -> Option<u64> {
    let eff_scale = if scale == 0 { 1 } else { scale };
    let base = match icon {
        TabStatusIcon::Agent(status) => status_anim_step_ms(status),
        TabStatusIcon::HighOutput | TabStatusIcon::ShellRunning => Some(STATUS_ANIM_FAST_STEP_MS),
        TabStatusIcon::ShellPrompt => None,
    };
    match base {
        Some(step) => Some(step.saturating_mul(eff_scale)),
        None => None,
    }
}

/// Computes the `0..64` status atlas frame index for a resolved [`TabStatusIcon`] at `elapsed_ms`.
#[inline]
pub const fn tab_status_anim_frame_at_elapsed(icon: TabStatusIcon, elapsed_ms: u64) -> Option<u8> {
    tab_status_anim_frame_at_elapsed_scaled(icon, elapsed_ms, 1)
}

/// Computes the `0..64` status atlas frame index for a resolved [`TabStatusIcon`] at `elapsed_ms`
/// with its animation step duration scaled by `scale` (clamped to `>= 1`).
#[inline]
pub const fn tab_status_anim_frame_at_elapsed_scaled(
    icon: TabStatusIcon,
    elapsed_ms: u64,
    scale: u64,
) -> Option<u8> {
    let frame = match tab_status_anim_step_ms_scaled(icon, scale) {
        Some(step_ms) => ((elapsed_ms / step_ms) % (STATUS_FRAMES_PER_STATE as u64)) as u8,
        None => 0,
    };
    tab_status_icon_frame_index(icon, frame)
}

/// Identifies which GPU icon atlas an [`IconInstance`] samples from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IconAtlasKind {
    /// 8×8 grid (`512×512`) of 64 workspace preset icons.
    #[default]
    Workspace,
    /// 4×4 grid (`256×256`) of 16 modern Macintosh UI control icons.
    Ui,
    /// 8×8 grid (`512×512`) of 40 animated agent status icon frames (rows `0..4`, 8 frames each).
    Status,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadInstance {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub color: [f32; 4],
    pub radius: f32,
}

/// Semantic rendering category for a [`GlyphRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GlyphKind {
    #[default]
    Text,
    ProceduralMask,
    Ligature,
    NerdSymbol,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GlyphRequest {
    pub x: f32,
    pub y: f32,
    pub grapheme: SmallVec<[char; 4]>,
    pub cell_span: u8,
    pub color: [f32; 4],
    pub bold: bool,
    pub italic: bool,
    pub scale: f32,
    pub kind: GlyphKind,
    pub draw_constraint_cells: u8,
    /// When `true`, GPU renderers route this glyph to the independent UI font atlas instead
    /// of the terminal monospace atlas.
    pub use_ui_font: bool,
    /// Optional explicit logical height (pt) for oversized UI chrome glyphs such as the
    /// full-height far-right top-bar workspace title.
    pub target_height_pt: Option<f32>,
}

impl GlyphRequest {
    /// Constructs a regular terminal [`GlyphKind::Text`] glyph request constrained to `cell_span.max(1)`.
    #[allow(clippy::too_many_arguments)]
    pub fn text(
        x: f32,
        y: f32,
        grapheme: SmallVec<[char; 4]>,
        cell_span: u8,
        color: [f32; 4],
        bold: bool,
        italic: bool,
        scale: f32,
    ) -> Self {
        Self {
            x,
            y,
            grapheme,
            cell_span,
            color,
            bold,
            italic,
            scale,
            kind: GlyphKind::Text,
            draw_constraint_cells: cell_span.max(1),
            use_ui_font: false,
            target_height_pt: None,
        }
    }

    /// Constructs a UI-atlas [`GlyphKind::Text`] glyph request (`use_ui_font = true`).
    #[allow(clippy::too_many_arguments)]
    pub fn ui_text(
        x: f32,
        y: f32,
        grapheme: SmallVec<[char; 4]>,
        cell_span: u8,
        color: [f32; 4],
        bold: bool,
        italic: bool,
        scale: f32,
        target_height_pt: Option<f32>,
    ) -> Self {
        Self {
            x,
            y,
            grapheme,
            cell_span,
            color,
            bold,
            italic,
            scale,
            kind: GlyphKind::Text,
            draw_constraint_cells: cell_span.max(1),
            use_ui_font: true,
            target_height_pt,
        }
    }
}

/// Measured logical glyph advance metrics for the active UI font family & size.
///
/// Populated once on UI font load/rebuild by CoreText (macOS, in logical pt) or DirectWrite
/// (Windows, in DIPs) at `scale = 1.0`. Eliminates hardcoded character-width heuristics so
/// monospace fonts (e.g. `JetBrains Mono`) keep uniform character spacing while proportional
/// UI fonts (e.g. `SF Pro`, `Segoe UI`, `PingFang SC`) use exact real glyph widths for layout,
/// centering, word-wrapping, and `TextFieldState` caret/selection geometry.
#[derive(Debug, Clone, PartialEq)]
pub struct UiFontMetrics {
    /// Nominal character advance in logical coordinates (exact pitch for monospace fonts;
    /// tabular `'0'` advance for proportional fonts).
    pub cell_w: f32,
    /// Line box height in logical coordinates (`ascent + descent + leading`).
    pub cell_h: f32,
    /// `true` when the active UI font is monospaced (`'M'` and `'i'` share equal advance).
    pub is_monospace: bool,
    /// Measured logical advances for printable ASCII `0x20..=0x7E` (95 entries), Regular weight.
    pub ascii_regular: [f32; 95],
    /// Measured logical advances for printable ASCII `0x20..=0x7E` (95 entries), Bold weight.
    pub ascii_bold: [f32; 95],
    /// Measured logical advance of a representative wide CJK ideograph (`'中'`).
    pub wide_advance: f32,
    /// Measured logical advance of password bullet (`'•'`, U+2022).
    pub bullet_advance: f32,
    /// Measured logical advance of ellipsis (`'…'`, U+2026).
    pub ellipsis_advance: f32,
}

impl UiFontMetrics {
    /// Uniform fallback metrics used in headless tests or before the GPU backend pushes
    /// measured platform font advances. Uses clean uniform ASCII advances (no fake width
    /// multipliers) and `2.0 * cell_w` for wide CJK characters.
    pub fn fallback(cell_w: f32, cell_h: f32) -> Self {
        let cw = if cell_w.is_finite() && cell_w > 0.0 {
            cell_w
        } else {
            7.5
        };
        let ch = if cell_h.is_finite() && cell_h > 0.0 {
            cell_h
        } else {
            15.5
        };
        Self {
            cell_w: cw,
            cell_h: ch,
            is_monospace: true,
            ascii_regular: [cw; 95],
            ascii_bold: [cw; 95],
            wide_advance: cw * 2.0,
            bullet_advance: cw,
            ellipsis_advance: cw,
        }
    }

    /// Proportionally rescales every advance when `ui_font_size` changes before the GPU
    /// backend finishes rebuilding the new UI font atlas.
    pub fn scaled(&self, factor: f32) -> Self {
        let f = if factor.is_finite() && factor > 0.0 {
            factor
        } else {
            1.0
        };
        let mut ascii_regular = self.ascii_regular;
        let mut ascii_bold = self.ascii_bold;
        for v in &mut ascii_regular {
            *v *= f;
        }
        for v in &mut ascii_bold {
            *v *= f;
        }
        Self {
            cell_w: self.cell_w * f,
            cell_h: self.cell_h * f,
            is_monospace: self.is_monospace,
            ascii_regular,
            ascii_bold,
            wide_advance: self.wide_advance * f,
            bullet_advance: self.bullet_advance * f,
            ellipsis_advance: self.ellipsis_advance * f,
        }
    }

    /// Returns the measured logical advance for `ch` at `bold` and `scale`.
    #[inline]
    pub fn char_advance(&self, ch: char, bold: bool, scale: f32) -> f32 {
        let s = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let base = if (' '..='~').contains(&ch) {
            let idx = (ch as u32 - 0x20) as usize;
            if bold {
                self.ascii_bold[idx]
            } else {
                self.ascii_regular[idx]
            }
        } else if ch == '\u{2022}' {
            self.bullet_advance
        } else if ch == '\u{2026}' {
            self.ellipsis_advance
        } else if is_wide_ui_char(ch) {
            self.wide_advance
        } else {
            self.cell_w
        };
        base * s
    }

    /// Measures UI string width in logical coordinates using the active UI font's real advances.
    #[inline]
    pub fn measure_text(&self, text: &str, bold: bool, scale: f32) -> f32 {
        text.chars()
            .map(|ch| self.char_advance(ch, bold, scale))
            .sum()
    }

    /// Measures the prefix of `char_count` Unicode scalars in logical coordinates.
    #[inline]
    pub fn measure_prefix(&self, text: &str, char_count: usize, bold: bool, scale: f32) -> f32 {
        text.chars()
            .take(char_count)
            .map(|ch| self.char_advance(ch, bold, scale))
            .sum()
    }

    /// Stable quantized fingerprint for `RenderKey` deduplication across UI font switches.
    pub fn metrics_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |v: u32| {
            h ^= u64::from(v);
            h = h.wrapping_mul(0x0100_0000_01b3);
        };
        let q = |x: f32| -> u32 {
            if x.is_finite() && x > 0.0 {
                (x.clamp(0.0, 1000.0) * 100.0).round() as u32
            } else {
                0
            }
        };
        feed(q(self.cell_w));
        feed(q(self.cell_h));
        feed(u32::from(self.is_monospace));
        feed(q(self.wide_advance));
        feed(q(self.bullet_advance));
        feed(q(self.ellipsis_advance));
        for &v in &self.ascii_regular {
            feed(q(v));
        }
        for &v in &self.ascii_bold {
            feed(q(v));
        }
        h
    }
}

impl Default for UiFontMetrics {
    fn default() -> Self {
        Self::fallback(7.5, 15.5)
    }
}

/// Native-shaped UI chrome text run routed to the independent UI font renderer
/// (CoreText `CTLine` on macOS, DirectWrite `IDWriteTextAnalyzer` on Windows).
///
/// Unlike terminal grid [`GlyphRequest`] cells, UI runs are shaped as complete strings with
/// authentic font advances, kerning, multi-codepoint grapheme clustering, and script fallback,
/// and rasterized natively at 1:1 physical pixels for `ui_font_size * scale`.
#[derive(Debug, Clone, PartialEq)]
pub struct UiTextRun {
    pub text: String,
    pub x: f32,
    pub y: f32,
    /// Available horizontal extent in logical coordinates (`[x, x + max_w]`).
    pub max_w: f32,
    /// Horizontal scroll offset in logical coordinates (editable text inputs; `0.0` otherwise).
    pub scroll_x: f32,
    pub color: [f32; 4],
    pub bold: bool,
    /// Size multiplier relative to `config.ui_font_size` (rasterized natively, not GPU-scaled).
    pub scale: f32,
    /// Line box height in logical coordinates (`ui.cell_h * scale`) for vertical alignment.
    pub line_h: f32,
    /// When `true` and `scroll_x == 0.0`, truncate overflowing text cleanly with `"…"`.
    pub ellipsis: bool,
}

/// Shared integer physical-pixel terminal grid geometry derived from the logical
/// viewport, `ViewportTransform`, and display backing scale.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SnappedGrid {
    pub origin_x_px: f32,
    pub origin_y_px: f32,
    pub cell_w_px: f32,
    pub cell_h_px: f32,
    pub scale: f32,
    /// Vertical sub-row smooth-scroll shift in physical pixels (`> 0` shifts content downward to
    /// reveal `overscan_above`; `< 0` shifts content upward to reveal `overscan_below`).
    pub scroll_offset_px: f32,
}

impl SnappedGrid {
    /// Converts the snapped physical-pixel grid origin back to logical points.
    #[inline]
    pub fn origin_pt(&self) -> (f32, f32) {
        let s = if self.scale > 0.0 { self.scale } else { 1.0 };
        (self.origin_x_px / s, self.origin_y_px / s)
    }

    /// Maps a client-relative physical-pixel coordinate `(x_px, y_px)` onto a grid cell
    /// `(col, row)`, accounting for [`Self::scroll_offset_px`] and clamping partial overscan
    /// strips inside the terminal viewport to `0..rows`. Returns `None` when outside the
    /// terminal grid viewport or when grid metrics are invalid.
    pub fn hit_test_cell_px(
        &self,
        x_px: f32,
        y_px: f32,
        cols: u16,
        rows: u16,
    ) -> Option<(u16, u16)> {
        if cols == 0
            || rows == 0
            || self.cell_w_px <= 0.0
            || self.cell_h_px <= 0.0
            || !x_px.is_finite()
            || !y_px.is_finite()
            || x_px < self.origin_x_px
            || y_px < self.origin_y_px
        {
            return None;
        }
        let max_y_px = self.origin_y_px + f32::from(rows) * self.cell_h_px;
        if y_px >= max_y_px {
            return None;
        }
        let col_f = ((x_px - self.origin_x_px) / self.cell_w_px).floor();
        if col_f < 0.0 || col_f >= f32::from(cols) {
            return None;
        }
        let scroll_y = if self.scroll_offset_px.is_finite() {
            self.scroll_offset_px.round()
        } else {
            0.0
        };
        let row_f = ((y_px - (self.origin_y_px + scroll_y)) / self.cell_h_px).floor();
        let clamped_row = row_f.clamp(0.0, f32::from(rows - 1)) as u16;
        Some((col_f as u16, clamped_row))
    }
}

/// Snaps the terminal grid origin and cell dimensions to integer physical pixels.
pub fn snap_terminal_grid(vp: RectF, tf: &ViewportTransform, backing_scale: f32) -> SnappedGrid {
    let s = if backing_scale.is_finite() {
        backing_scale.max(0.5)
    } else {
        1.0
    };
    let origin_x_px = ((vp.x + tf.offset_x) * s).round();
    let origin_y_px = ((vp.y + tf.offset_y) * s).round();
    let cell_w_px = (tf.cell_w * tf.scale * s).round().max(1.0);
    let cell_h_px = (tf.cell_h * tf.scale * s).round().max(1.0);
    SnappedGrid {
        origin_x_px,
        origin_y_px,
        cell_w_px,
        cell_h_px,
        scale: s,
        scroll_offset_px: 0.0,
    }
}

/// Additional rendering options consumed by [`build_scene_with_opts`].
#[derive(Debug, Clone, PartialEq)]
pub struct SceneRenderOpts {
    pub backing_scale: f32,
    pub minimum_contrast: f32,
    pub ui_cell_w: f32,
    pub ui_cell_h: f32,
    pub ui_font_size: f32,
    /// Optional full per-character logical advance table for the active UI font.
    pub ui_font_metrics: Option<Arc<UiFontMetrics>>,
    /// Cursor opacity in `0.0..=1.0` (driven by blink/breathing animation; `1.0` when solid).
    pub cursor_alpha: f32,
    /// Vertical sub-row smooth-scroll shift in physical pixels (`> 0` shifts content downward to
    /// reveal `overscan_above`; `< 0` shifts content upward to reveal `overscan_below`).
    pub scroll_offset_px: f32,
    /// Multiplier applied to tab status icon animation step durations (`1` = normal, `2` = Saver).
    pub status_anim_scale: u64,
    /// Transient in-window toast for `ReloadConfig` (`(message, is_error)`).
    pub reload_toast: Option<(String, bool)>,
    /// Virtual cursor position in viewport cell coords when **Selection Mode** is active.
    pub selection_mode_cursor: Option<(u16, u16)>,
    /// Whether **Selection Mode** badge should be rendered.
    pub selection_mode_active: bool,
    /// Visible search match highlights in viewport cell coordinates: `(start_col, end_col, vp_row, is_current)`.
    pub search_highlights: Vec<(u16, u16, u16, bool)>,
}

impl Default for SceneRenderOpts {
    fn default() -> Self {
        Self {
            backing_scale: 1.0,
            minimum_contrast: DEFAULT_MINIMUM_CONTRAST,
            ui_cell_w: 7.5,
            ui_cell_h: 15.5,
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            ui_font_metrics: None,
            cursor_alpha: 1.0,
            scroll_offset_px: 0.0,
            status_anim_scale: 1,
            reload_toast: None,
            selection_mode_cursor: None,
            selection_mode_active: false,
            search_highlights: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct UiRenderMetrics {
    cell_w: f32,
    cell_h: f32,
    font_size: f32,
    term_ui_scale: f32,
    font_metrics: Arc<UiFontMetrics>,
}

#[inline]
fn center_ui_text_y(rect: RectF, ui_cell_h: f32, logical_scale: f32) -> f32 {
    rect.y + ((rect.h - ui_cell_h * logical_scale) * 0.5).max(0.0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IconInstance {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub icon_index: u8, // 0..63 for Workspace (8x8), 0..15 for Ui (4x4), 0..39 for Status (8x8)
    pub alpha: f32,
    pub atlas: IconAtlasKind,
}

/// Hardware-scissored overlay draw layer (modals, scrollable panels, inline editors, menus).
///
/// Backends convert `clip_rect` from logical pt to physical pixels, clamp to surface bounds,
/// and skip the entire layer whenever clamped physical width or height is `0`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OverlayLayer {
    pub clip_rect: Option<RectF>,
    pub quads: Vec<QuadInstance>,
    pub glyphs: Vec<GlyphRequest>,
    pub ui_texts: Vec<UiTextRun>,
    pub icons: Vec<IconInstance>,
}

impl OverlayLayer {
    pub fn is_empty(&self) -> bool {
        self.quads.is_empty()
            && self.glyphs.is_empty()
            && self.ui_texts.is_empty()
            && self.icons.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SceneFrame {
    pub win_w: f32,
    pub win_h: f32,
    pub clear_color: [f32; 4],
    pub bg_quads: Vec<QuadInstance>,
    pub glyphs: Vec<GlyphRequest>,
    /// Terminal-viewport-clipped overlay quads (non-block cursor & hovered URL underlines)
    /// drawn in Pass 2.5 under [`Self::terminal_clip_rect`].
    pub terminal_overlay_quads: Vec<QuadInstance>,
    /// Optional logical-pt hardware scissor rect clipping Pass 1/2/2.5 terminal geometry during
    /// sub-row smooth scrolling.
    pub terminal_clip_rect: Option<RectF>,
    pub overlay_quads: Vec<QuadInstance>,
    pub overlay_glyphs: Vec<GlyphRequest>,
    pub overlay_ui_texts: Vec<UiTextRun>,
    pub overlay_icons: Vec<IconInstance>,
    pub overlay_layers: Vec<OverlayLayer>,
    /// Explicit logical-pt IME candidate anchor (topbar inline rename, modal field, or terminal cursor).
    pub ime_cursor_rect: Option<RectF>,
    pub terminal_viewport_transform: ViewportTransform,
    pub terminal_snapped_grid: SnappedGrid,
    pub chrome: ChromeLayout,
}

#[inline]
fn vt_to_core_rgb(c: dorat_vt::Rgb) -> Rgb {
    Rgb::new(c.r, c.g, c.b)
}

#[inline]
fn blend_50(fg: Rgb, bg: Rgb) -> Rgb {
    Rgb::new(
        ((u16::from(fg.r) + u16::from(bg.r)) / 2) as u8,
        ((u16::from(fg.g) + u16::from(bg.g)) / 2) as u8,
        ((u16::from(fg.b) + u16::from(bg.b)) / 2) as u8,
    )
}

#[inline]
fn lerp_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        (f32::from(x) + (f32::from(y) - f32::from(x)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgb::new(mix(a.r, b.r), mix(a.g, b.g), mix(a.b, b.b))
}

/// Builds a complete GPU `SceneFrame` for the active terminal grid, cursor, IME preedit,
/// URL hover underlines, top bar, inline tab rename, exit banner, empty workspace state,
/// popovers, hardware-scissored modals, and selection context menu.
#[allow(clippy::too_many_arguments)]
pub fn build_scene(
    render_frame: Option<&RenderFrame>,
    chrome: ChromeLayout,
    theme: &GhosttyTheme,
    palette: &ChromePalette,
    cell_w: f32,
    cell_h: f32,
    opacity: f32,
    focused: bool,
    preedit: Option<&str>,
) -> SceneFrame {
    build_scene_with_status_anim(
        render_frame,
        chrome,
        theme,
        palette,
        cell_w,
        cell_h,
        opacity,
        focused,
        preedit,
        0,
    )
}

/// Builds a complete GPU `SceneFrame` with tab agent status icon frames sampled at
/// `status_anim_elapsed_ms` relative to the window's monotonic animation epoch.
#[allow(clippy::too_many_arguments)]
pub fn build_scene_with_status_anim(
    render_frame: Option<&RenderFrame>,
    chrome: ChromeLayout,
    theme: &GhosttyTheme,
    palette: &ChromePalette,
    cell_w: f32,
    cell_h: f32,
    opacity: f32,
    focused: bool,
    preedit: Option<&str>,
    status_anim_elapsed_ms: u64,
) -> SceneFrame {
    build_scene_with_opts(
        render_frame,
        chrome,
        theme,
        palette,
        cell_w,
        cell_h,
        opacity,
        focused,
        preedit,
        status_anim_elapsed_ms,
        SceneRenderOpts::default(),
    )
}

/// Builds a complete GPU `SceneFrame` using explicit display `backing_scale` grid snapping,
/// WCAG `minimum_contrast`, and tab agent status icon animation timestamp.
#[allow(clippy::too_many_arguments)]
pub fn build_scene_with_opts(
    render_frame: Option<&RenderFrame>,
    chrome: ChromeLayout,
    theme: &GhosttyTheme,
    palette: &ChromePalette,
    cell_w: f32,
    cell_h: f32,
    opacity: f32,
    focused: bool,
    preedit: Option<&str>,
    status_anim_elapsed_ms: u64,
    opts: SceneRenderOpts,
) -> SceneFrame {
    let opacity = if opacity.is_finite() {
        opacity.clamp(0.1, 1.0)
    } else {
        1.0
    };
    let vp = chrome.terminal_viewport;
    let (pty_cols, pty_rows) = render_frame
        .map(|f| (f.cols.max(1), f.rows.max(1)))
        .unwrap_or((MIN_COLS, MIN_ROWS));
    // Desktop clients strictly use 1:1 unscaled cells (scale = 1.0, offset = 0.0).
    let tf = ViewportTransform::unscaled(pty_cols, pty_rows, cell_w, cell_h);
    let raw_scroll_px = if opts.scroll_offset_px.is_finite() {
        opts.scroll_offset_px
    } else {
        0.0
    };
    let mut scroll_y_px = raw_scroll_px.round();
    if scroll_y_px == 0.0 {
        scroll_y_px = 0.0;
    }
    let cursor_alpha = if opts.cursor_alpha.is_finite() {
        opts.cursor_alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let status_anim_scale = opts.status_anim_scale.max(1);

    let mut grid = snap_terminal_grid(vp, &tf, opts.backing_scale);
    grid.scroll_offset_px = scroll_y_px;

    let default_bg = render_frame
        .map(|f| vt_to_core_rgb(f.default_bg))
        .unwrap_or(theme.background);
    let default_fg = render_frame
        .map(|f| vt_to_core_rgb(f.default_fg))
        .unwrap_or(theme.foreground);
    let clear_color = default_bg.to_f32_rgba(opacity);

    let mut bg_quads = Vec::with_capacity(256);
    let mut glyphs = Vec::with_capacity(512);
    let mut terminal_overlay_quads = Vec::with_capacity(8);
    let mut overlay_quads = Vec::with_capacity(64);
    let mut overlay_glyphs = Vec::with_capacity(16);
    let mut overlay_ui_texts = Vec::with_capacity(32);
    let mut overlay_icons = Vec::with_capacity(16);
    let mut overlay_layers: Vec<OverlayLayer> = Vec::new();
    let mut ime_cursor_rect: Option<RectF> = None;

    let terminal_clip_rect = if render_frame.is_some() && scroll_y_px.abs() >= 1.0 {
        Some(vp)
    } else {
        None
    };

    let suppress_terminal_preedit = chrome.modal.is_some()
        || chrome.inline_tab_rename.is_some()
        || chrome.context_menu.is_some()
        || chrome.search_bar.as_ref().is_some_and(|sb| sb.focused)
        || opts.selection_mode_active;
    let effective_terminal_preedit = if suppress_terminal_preedit {
        None
    } else {
        preedit
    };

    let hovered_spans: &[CellSpan] = if chrome.modal.is_none() {
        chrome.hovered_url_spans.as_slice()
    } else {
        &[]
    };

    if let Some(frame) = render_frame {
        let term_ime = emit_terminal_grid(
            frame,
            vp,
            &tf,
            grid,
            theme,
            palette,
            default_fg,
            default_bg,
            focused && !suppress_terminal_preedit,
            cursor_alpha,
            effective_terminal_preedit,
            opts.minimum_contrast,
            hovered_spans,
            chrome.hovered_url_clickable,
            &mut bg_quads,
            &mut glyphs,
            &mut terminal_overlay_quads,
            &mut overlay_quads,
            &mut overlay_glyphs,
        );
        ime_cursor_rect = term_ime;
    }

    let safe_cell_w = if cell_w.is_finite() {
        cell_w.max(1.0)
    } else {
        7.5
    };
    let safe_cell_h = if cell_h.is_finite() {
        cell_h.max(1.0)
    } else {
        15.5
    };
    let term_ui_scale = (7.5 / safe_cell_w).min(15.5 / safe_cell_h);
    let ui_defaults = UiMetrics::from_font_size(opts.ui_font_size);
    let ui_cell_w = if opts.ui_cell_w.is_finite() && opts.ui_cell_w > 0.0 {
        opts.ui_cell_w
    } else {
        ui_defaults.char_w
    };
    let ui_cell_h = if opts.ui_cell_h.is_finite() && opts.ui_cell_h > 0.0 {
        opts.ui_cell_h
    } else {
        ui_defaults.cell_h
    };
    let font_metrics = opts
        .ui_font_metrics
        .unwrap_or_else(|| Arc::new(UiFontMetrics::fallback(ui_cell_w, ui_cell_h)));
    let ui = UiRenderMetrics {
        cell_w: ui_cell_w,
        cell_h: ui_cell_h,
        font_size: ui_defaults.font_size,
        term_ui_scale,
        font_metrics,
    };

    if let Some(sb) = &chrome.search_bar {
        let mut layer = OverlayLayer {
            clip_rect: Some(RectF::new(
                sb.rect.x - 1.0,
                sb.rect.y - 1.0,
                sb.rect.w + 2.0,
                sb.rect.h + 2.0,
            )),
            ..OverlayLayer::default()
        };
        let border_color = if sb.has_error {
            palette.danger.to_f32_rgba(0.95)
        } else if sb.focused {
            palette.accent.to_f32_rgba(0.9)
        } else {
            palette.border.to_f32_rgba(0.8)
        };
        layer.quads.push(QuadInstance {
            x: sb.rect.x - 1.0,
            y: sb.rect.y - 1.0,
            w: sb.rect.w + 2.0,
            h: sb.rect.h + 2.0,
            color: border_color,
            radius: 7.0,
        });
        layer.quads.push(QuadInstance {
            x: sb.rect.x,
            y: sb.rect.y,
            w: sb.rect.w,
            h: sb.rect.h,
            color: palette.bar_bg.to_f32_rgba(0.96),
            radius: 6.0,
        });
        let caret = emit_text_field(
            sb.input_rect,
            &sb.field,
            sb.focused,
            palette,
            &ui,
            &mut layer.quads,
            &mut layer.ui_texts,
        );
        if sb.focused {
            ime_cursor_rect = Some(caret);
        }
        let scale = 0.78_f32;
        let line_h = ui.cell_h * scale;
        let count_x = sb.input_rect.right() + 4.0;
        let count_max_w = (sb.case_rect.x - count_x - 4.0).max(0.0);
        layer.ui_texts.push(UiTextRun {
            x: count_x,
            y: sb.rect.y + ((sb.rect.h - line_h) * 0.5).max(0.0),
            max_w: count_max_w,
            line_h,
            text: sb.count_label.clone(),
            color: if sb.has_error {
                palette.danger.to_f32_rgba(1.0)
            } else {
                palette.fg_muted.to_f32_rgba(1.0)
            },
            bold: false,
            scale,
            ellipsis: true,
            scroll_x: 0.0,
        });
        for (rect, label, active) in [
            (sb.case_rect, "Aa", sb.case_sensitive),
            (sb.regex_rect, ".*", sb.regex_mode),
            (sb.close_rect, "×", false),
        ] {
            if active {
                layer.quads.push(QuadInstance {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    color: palette.accent.to_f32_rgba(0.28),
                    radius: 4.0,
                });
            }
            let tw = ui.font_metrics.measure_text(label, active, scale);
            layer.ui_texts.push(UiTextRun {
                x: rect.x + ((rect.w - tw) * 0.5).max(0.0),
                y: rect.y + ((rect.h - line_h) * 0.5).max(0.0),
                max_w: rect.w,
                line_h,
                text: label.to_string(),
                color: if active {
                    palette.accent.to_f32_rgba(1.0)
                } else {
                    palette.fg.to_f32_rgba(0.9)
                },
                bold: active,
                scale,
                ellipsis: false,
                scroll_x: 0.0,
            });
        }
        overlay_layers.push(layer);
    }

    if opts.selection_mode_active {
        let label = "SELECTION";
        let scale = 0.78_f32;
        let text_w = ui.font_metrics.measure_text(label, true, scale);
        let pill_w = text_w + 16.0;
        let line_h = ui.cell_h * scale;
        let pill_h = (line_h + 8.0).max(20.0);
        let pill_x = (vp.right() - pill_w - 10.0).max(vp.x + 4.0);
        let pill_y = (vp.bottom() - pill_h - 10.0).max(vp.y + 4.0);
        let mut layer = OverlayLayer::default();
        layer.quads.push(QuadInstance {
            x: pill_x,
            y: pill_y,
            w: pill_w,
            h: pill_h,
            color: palette.accent.to_f32_rgba(0.92),
            radius: 5.0,
        });
        layer.ui_texts.push(UiTextRun {
            x: pill_x + 8.0,
            y: pill_y + ((pill_h - line_h) * 0.5).max(0.0),
            max_w: text_w + 2.0,
            line_h,
            text: label.to_string(),
            color: palette.bar_bg.to_f32_rgba(1.0),
            bold: true,
            scale,
            ellipsis: false,
            scroll_x: 0.0,
        });
        overlay_layers.push(layer);
    }

    emit_chrome(
        &chrome,
        palette,
        &ui,
        status_anim_elapsed_ms,
        status_anim_scale,
        &mut overlay_quads,
        &mut overlay_ui_texts,
        &mut overlay_icons,
        &mut overlay_layers,
        &mut ime_cursor_rect,
    );

    if let Some(modal) = &chrome.modal {
        emit_modal(
            modal,
            palette,
            &ui,
            chrome.win_w,
            chrome.win_h,
            &mut overlay_layers,
            &mut ime_cursor_rect,
        );
    }

    if let Some(menu) = &chrome.context_menu {
        emit_context_menu(menu, palette, &ui, &mut overlay_layers);
    }

    if !opts.search_highlights.is_empty() {
        let s = grid.scale.max(1.0);
        let cw = grid.cell_w_px / s;
        let ch = grid.cell_h_px / s;
        let ox = grid.origin_x_px / s;
        let oy = grid.origin_y_px / s + scroll_y_px / s;
        for &(sc, ec, row, is_current) in &opts.search_highlights {
            let color = palette.accent.to_f32_rgba(if is_current { 0.45 } else { 0.22 });
            terminal_overlay_quads.push(QuadInstance {
                x: ox + f32::from(sc) * cw,
                y: oy + f32::from(row) * ch,
                w: f32::from(ec.saturating_sub(sc) + 1) * cw,
                h: ch,
                color,
                radius: 2.0,
            });
        }
    }

    if let Some((col, row)) = opts.selection_mode_cursor {
        let s = grid.scale.max(1.0);
        let cw = grid.cell_w_px / s;
        let ch = grid.cell_h_px / s;
        let cx = grid.origin_x_px / s + f32::from(col) * cw;
        let cy = grid.origin_y_px / s + f32::from(row) * ch + scroll_y_px / s;
        let accent = palette.accent.to_f32_rgba(0.95);
        let t = 2.0_f32;
        terminal_overlay_quads.push(QuadInstance { x: cx, y: cy, w: cw, h: t, color: accent, radius: 0.0 });
        terminal_overlay_quads.push(QuadInstance { x: cx, y: cy + ch - t, w: cw, h: t, color: accent, radius: 0.0 });
        terminal_overlay_quads.push(QuadInstance { x: cx, y: cy, w: t, h: ch, color: accent, radius: 0.0 });
        terminal_overlay_quads.push(QuadInstance { x: cx + cw - t, y: cy, w: t, h: ch, color: accent, radius: 0.0 });
    }

    if let Some((msg, is_error)) = &opts.reload_toast {
        let scale = 0.85_f32;
        let max_w = (chrome.win_w - 40.0).max(80.0);
        let text_w = ui
            .font_metrics
            .measure_text(msg, false, scale)
            .min(max_w - 24.0);
        let pill_w = (text_w + 24.0).clamp(80.0, max_w);
        let line_h = ui.cell_h * scale;
        let pill_h = (line_h + 14.0).max(28.0);
        let pill_x = ((chrome.win_w - pill_w) * 0.5).max(8.0);
        let pill_y = (chrome.win_h - pill_h - 16.0).max(chrome.terminal_viewport.y + 8.0);
        let mut layer = OverlayLayer::default();
        layer.quads.push(QuadInstance {
            x: pill_x,
            y: pill_y,
            w: pill_w,
            h: pill_h,
            color: palette.bar_bg.to_f32_rgba(0.95),
            radius: 8.0,
        });
        layer.ui_texts.push(UiTextRun {
            x: pill_x + 12.0,
            y: pill_y + ((pill_h - line_h) * 0.5).max(0.0),
            max_w: (pill_w - 24.0).max(0.0),
            line_h,
            text: msg.clone(),
            color: if *is_error {
                palette.danger.to_f32_rgba(1.0)
            } else {
                palette.fg.to_f32_rgba(1.0)
            },
            bold: false,
            scale,
            ellipsis: true,
            scroll_x: 0.0,
        });
        overlay_layers.push(layer);
    }

    SceneFrame {
        win_w: chrome.win_w,
        win_h: chrome.win_h,
        clear_color,
        bg_quads,
        glyphs,
        terminal_overlay_quads,
        terminal_clip_rect,
        overlay_quads,
        overlay_glyphs,
        overlay_ui_texts,
        overlay_icons,
        overlay_layers,
        ime_cursor_rect,
        terminal_viewport_transform: tf,
        terminal_snapped_grid: grid,
        chrome,
    }
}
