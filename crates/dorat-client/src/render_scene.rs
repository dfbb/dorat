//! Shared GPU scene builder turning `dorat_vt::RenderFrame` + `ChromeLayout` into
//! platform-independent quad, glyph, icon, and hardware-scissored `OverlayLayer`
//! primitives consumed by macOS Metal and Windows D3D11.

use std::sync::Arc;

use dorat_core::config::{CursorBlinkMode, DEFAULT_MINIMUM_CONTRAST, DEFAULT_UI_FONT_SIZE};
use dorat_core::grid::{MIN_COLS, MIN_ROWS, ViewportTransform};
use dorat_core::icons::{
    STATUS_FRAMES_PER_STATE, UiIconId, status_icon_frame_index, tab_status_icon_frame_index,
};
use dorat_core::power::PowerTier;
use dorat_core::theme::{
    ChromePalette, GhosttyTheme, SelectionColor, ensure_minimum_contrast, is_nerd_font_symbol,
    no_min_contrast_char,
};
use dorat_core::workspace::{TabAgentStatus, TabStatusIcon};
use dorat_core::Rgb;
use dorat_vt::{CursorStyle, RenderFrame, UnderlineStyle};
use smallvec::SmallVec;

use crate::box_drawing::{box_drawing_rects, is_procedural_mask_glyph};
use crate::chrome::{ChromeButton, ChromeLayout, RectF, UiMetrics};
use crate::content_processor::CellSpan;
use crate::modals::{
    ContextMenuItemLayout, ContextMenuLayout, ModalButtonVisual, ModalFontRowVisual,
    ModalIconTileVisual,
    ModalLabelVisual, ModalLayout, ModalProgressBarVisual, ModalSectionCard, ModalSwatchCardVisual,
    ModalTextFieldVisual,
};
use crate::text_field::{TextFieldState, is_wide_ui_char};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PreCursorCellStyle {
    eff_fg: Rgb,
    eff_bg: Rgb,
    has_explicit_bg: bool,
    bold: bool,
    italic: bool,
    faint: bool,
    inverse: bool,
    selected: bool,
    underline: UnderlineStyle,
    underline_color: Option<Rgb>,
    overline: bool,
    strikethrough: bool,
}

#[inline]
fn is_ligature_op(ch: char) -> bool {
    matches!(
        ch,
        '!' | '#'
            | '$'
            | '%'
            | '&'
            | '*'
            | '+'
            | '-'
            | '.'
            | '/'
            | ':'
            | '<'
            | '='
            | '>'
            | '?'
            | '@'
            | '\\'
            | '^'
            | '_'
            | '|'
            | '~'
    )
}

#[inline]
fn is_ligature_candidate(cell: &dorat_vt::RenderCell) -> bool {
    cell.cell_span == 1
        && !cell.flags.invisible
        && cell.grapheme.len() == 1
        && is_ligature_op(cell.grapheme[0])
}

#[inline]
fn is_blank_for_symbol_borrow(cell: &dorat_vt::RenderCell) -> bool {
    if cell.cell_span == 0 {
        return false;
    }
    matches!(cell.grapheme.as_slice(), [] | ['\0' | ' ' | '\u{2002}'])
}

fn compute_pre_cursor_style(
    cell: &dorat_vt::RenderCell,
    theme: &GhosttyTheme,
    default_bg: Rgb,
    minimum_contrast: f32,
) -> PreCursorCellStyle {
    let raw_fg = vt_to_core_rgb(cell.fg);
    let raw_bg_opt = cell.bg.map(vt_to_core_rgb);
    let raw_bg = raw_bg_opt.unwrap_or(default_bg);

    // Step 1: SGR 7 inverse swap
    let (mut eff_fg, mut eff_bg, mut has_explicit_bg) = if cell.flags.inverse {
        (raw_bg, raw_fg, true)
    } else {
        (raw_fg, raw_bg, raw_bg_opt.is_some())
    };

    // Step 2: Selection overlay supporting Default / CellForeground / CellBackground / Rgb
    if cell.flags.selected {
        let base_fg = eff_fg;
        let base_bg = eff_bg;
        let both_default = theme.selection_background == SelectionColor::Default
            && theme.selection_foreground == SelectionColor::Default;
        eff_bg = match theme.selection_background {
            SelectionColor::Default | SelectionColor::CellForeground => base_fg,
            SelectionColor::CellBackground => base_bg,
            SelectionColor::Rgb(c) => c,
        };
        eff_fg = match theme.selection_foreground {
            SelectionColor::Default if both_default => base_bg,
            SelectionColor::Default | SelectionColor::CellForeground => base_fg,
            SelectionColor::CellBackground => base_bg,
            SelectionColor::Rgb(c) => c,
        };
        has_explicit_bg = true;
    }

    // Step 3: SGR 2 faint
    if cell.flags.faint && !cell.flags.selected {
        eff_fg = blend_50(eff_fg, eff_bg);
    }

    // Step 4: Minimum contrast (skip graphics codepoints even when followed by VS15/VS16)
    let exempt_min_contrast = cell
        .grapheme
        .first()
        .is_some_and(|&ch| no_min_contrast_char(ch));
    if !exempt_min_contrast {
        eff_fg = ensure_minimum_contrast(eff_fg, eff_bg, minimum_contrast);
    }

    PreCursorCellStyle {
        eff_fg,
        eff_bg,
        has_explicit_bg,
        bold: cell.flags.bold,
        italic: cell.flags.italic,
        faint: cell.flags.faint,
        inverse: cell.flags.inverse,
        selected: cell.flags.selected,
        underline: cell.flags.underline,
        underline_color: cell.underline_color.map(vt_to_core_rgb),
        overline: cell.flags.overline,
        strikethrough: cell.flags.strikethrough,
    }
}

#[inline]
fn cell_is_hovered(row_y: u16, col: u16, hovered_spans: &[CellSpan]) -> bool {
    hovered_spans.iter().any(|s| s.contains(col, row_y))
}

struct TerminalRowEmitCtx<'a> {
    row: &'a dorat_vt::RenderRow,
    row_styles: &'a [PreCursorCellStyle],
    grid: SnappedGrid,
    y0_px: f32,
    tf_scale: f32,
    palette: &'a ChromePalette,
    default_bg: Rgb,
    cursor_rgb: Rgb,
    cursor_text_rgb: Rgb,
    cursor_alpha: f32,
    cursor_row_active: bool,
    solid_block_cursor: bool,
    cursor_head_col: u16,
    cursor_span: u8,
    cursor_end_col: u16,
    minimum_contrast: f32,
    hovered_spans: &'a [CellSpan],
    hovered_clickable: bool,
}

fn emit_single_terminal_cell(
    ctx: &TerminalRowEmitCtx<'_>,
    col_idx: usize,
    bg_quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
) {
    let cell = &ctx.row.cells[col_idx];
    let style = ctx.row_styles[col_idx];
    let col = col_idx as u16;
    let s = ctx.grid.scale;
    let x0_px = ctx.grid.origin_x_px + f32::from(col) * ctx.grid.cell_w_px;
    let y0_px = ctx.y0_px;
    let cx = x0_px / s;
    let cy = y0_px / s;
    let single_cw = ctx.grid.cell_w_px / s;
    let single_ch = ctx.grid.cell_h_px / s;
    let span_u8 = cell.cell_span;
    let span_f = f32::from(span_u8.max(1));
    let span_w_px = span_f * ctx.grid.cell_w_px;

    let in_cursor =
        ctx.cursor_row_active && (ctx.cursor_head_col..ctx.cursor_end_col).contains(&col);
    let mut eff_fg = style.eff_fg;

    if in_cursor && ctx.solid_block_cursor {
        // Solid block cursor background goes underneath the glyph once on the wide head cell;
        // normal cell backgrounds are skipped across [cursor_head_col, cursor_end_col) so
        // wide tail spacers never paint over the right half of a wide block cursor.
        if col == ctx.cursor_head_col {
            let cur_w_px = f32::from(ctx.cursor_span) * ctx.grid.cell_w_px;
            let (eff_bg, mut cand_fg) = if ctx.cursor_alpha >= 0.99 {
                (ctx.cursor_rgb, ctx.cursor_text_rgb)
            } else {
                let bg = lerp_rgb(style.eff_bg, ctx.cursor_rgb, ctx.cursor_alpha);
                let fg = if ctx.cursor_alpha >= 0.5 {
                    ctx.cursor_text_rgb
                } else {
                    style.eff_fg
                };
                (bg, fg)
            };
            bg_quads.push(QuadInstance {
                x: cx,
                y: cy,
                w: cur_w_px / s,
                h: single_ch,
                color: eff_bg.to_f32_rgba(1.0),
                radius: 0.0,
            });
            let exempt_min_contrast = cell
                .grapheme
                .first()
                .is_some_and(|&ch| no_min_contrast_char(ch));
            if !exempt_min_contrast {
                cand_fg = ensure_minimum_contrast(cand_fg, eff_bg, ctx.minimum_contrast);
            }
            eff_fg = cand_fg;
        }
    } else if style.has_explicit_bg && style.eff_bg != ctx.default_bg {
        bg_quads.push(QuadInstance {
            x: cx,
            y: cy,
            w: single_cw,
            h: single_ch,
            color: style.eff_bg.to_f32_rgba(1.0),
            radius: 0.0,
        });
    }

    // Layer 2 of 3-layer link hover highlight: boost foreground toward accent with WCAG contrast.
    if !style.selected
        && !(in_cursor && ctx.solid_block_cursor)
        && cell_is_hovered(ctx.row.y, col, ctx.hovered_spans)
    {
        let fg_blend = if ctx.hovered_clickable { 0.45 } else { 0.28 };
        let bg_blend = if ctx.hovered_clickable { 0.22 } else { 0.14 };
        let boosted = lerp_rgb(eff_fg, ctx.palette.accent, fg_blend);
        let exempt_min_contrast = cell
            .grapheme
            .first()
            .is_some_and(|&ch| no_min_contrast_char(ch));
        eff_fg = if exempt_min_contrast {
            boosted
        } else {
            let approx_bg = lerp_rgb(style.eff_bg, ctx.palette.accent, bg_blend);
            ensure_minimum_contrast(boosted, approx_bg, ctx.minimum_contrast.max(3.0))
        };
    }

    // Skip spacer tail and invisible cells for decorations / glyphs.
    if span_u8 == 0 || cell.flags.invisible {
        return;
    }

    emit_cell_decorations(
        cell,
        x0_px,
        y0_px,
        span_w_px,
        ctx.grid.cell_h_px,
        s,
        span_u8,
        eff_fg,
        bg_quads,
    );

    if cell.grapheme.is_empty() {
        return;
    }
    let single_or_vs15 = match cell.grapheme.as_slice() {
        [ch] => Some(*ch),
        [ch, '\u{FE0E}'] => Some(*ch),
        _ => None,
    };
    if let Some(ch) = single_or_vs15 {
        if ch == ' ' || ch == '\0' {
            return;
        }
        if is_procedural_mask_glyph(ch) {
            let mut grapheme = SmallVec::new();
            grapheme.push(ch);
            glyphs.push(GlyphRequest {
                x: cx,
                y: cy,
                grapheme,
                cell_span: span_u8,
                color: eff_fg.to_f32_rgba(1.0),
                bold: cell.flags.bold,
                italic: cell.flags.italic,
                scale: ctx.tf_scale,
                kind: GlyphKind::ProceduralMask,
                draw_constraint_cells: span_u8.max(1),
                use_ui_font: false,
                target_height_pt: None,
            });
            return;
        }
        if let Some(rects) = box_drawing_rects(ch, span_w_px, ctx.grid.cell_h_px) {
            for r in rects {
                bg_quads.push(QuadInstance {
                    x: (x0_px + r.x) / s,
                    y: (y0_px + r.y) / s,
                    w: r.w / s,
                    h: r.h / s,
                    color: eff_fg.to_f32_rgba(r.alpha),
                    radius: 0.0,
                });
            }
            return;
        }
        if is_nerd_font_symbol(ch) {
            let draw_constraint_cells = if span_u8 >= 2 {
                span_u8
            } else {
                let next_in_cursor = ctx.cursor_row_active
                    && (ctx.cursor_head_col..ctx.cursor_end_col).contains(&col.saturating_add(1));
                let prev_is_non_graphics_symbol = col_idx > 0
                    && ctx.row.cells[col_idx - 1]
                        .grapheme
                        .first()
                        .is_some_and(|&prev_ch| {
                            is_nerd_font_symbol(prev_ch) && !no_min_contrast_char(prev_ch)
                        });
                let can_borrow = col_idx + 1 < ctx.row.cells.len()
                    && is_blank_for_symbol_borrow(&ctx.row.cells[col_idx + 1])
                    && !prev_is_non_graphics_symbol
                    && ctx.row_styles[col_idx + 1].eff_bg == style.eff_bg
                    && ctx.row_styles[col_idx + 1].selected == style.selected
                    && !in_cursor
                    && !next_in_cursor;
                if can_borrow { 2 } else { 1 }
            };
            glyphs.push(GlyphRequest {
                x: cx,
                y: cy,
                grapheme: cell.grapheme.clone(),
                cell_span: span_u8,
                color: eff_fg.to_f32_rgba(1.0),
                bold: cell.flags.bold,
                italic: cell.flags.italic,
                scale: ctx.tf_scale,
                kind: GlyphKind::NerdSymbol,
                draw_constraint_cells,
                use_ui_font: false,
                target_height_pt: None,
            });
            return;
        }
    }

    glyphs.push(GlyphRequest::text(
        cx,
        cy,
        cell.grapheme.clone(),
        span_u8,
        eff_fg.to_f32_rgba(1.0),
        cell.flags.bold,
        cell.flags.italic,
        ctx.tf_scale,
    ));
}

#[allow(clippy::too_many_arguments)]
fn emit_terminal_row(
    row: &dorat_vt::RenderRow,
    y0_px: f32,
    grid: SnappedGrid,
    tf_scale: f32,
    theme: &GhosttyTheme,
    palette: &ChromePalette,
    default_bg: Rgb,
    cursor_rgb: Rgb,
    cursor_text_rgb: Rgb,
    cursor_alpha: f32,
    cursor_row_active: bool,
    solid_block_cursor: bool,
    cursor_head_col: u16,
    cursor_span: u8,
    cursor_end_col: u16,
    minimum_contrast: f32,
    hovered_spans: &[CellSpan],
    hovered_clickable: bool,
    row_styles: &mut Vec<PreCursorCellStyle>,
    bg_quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
) {
    row_styles.clear();
    row_styles.extend(
        row.cells
            .iter()
            .map(|c| compute_pre_cursor_style(c, theme, default_bg, minimum_contrast)),
    );

    // Defensive wide-character selection guard: ensure any `(cell_span == 2, cell_span == 0)`
    // adjacent pair shares identical `selected` styling even on synthetic `RenderFrame`s.
    let mut wide_idx = 0usize;
    while wide_idx + 1 < row.cells.len() {
        if row.cells[wide_idx].cell_span == 2 && row.cells[wide_idx + 1].cell_span == 0 {
            let combined_selected =
                row.cells[wide_idx].flags.selected || row.cells[wide_idx + 1].flags.selected;
            if combined_selected != row_styles[wide_idx].selected {
                let mut head_cell = row.cells[wide_idx].clone();
                head_cell.flags.selected = combined_selected;
                row_styles[wide_idx] =
                    compute_pre_cursor_style(&head_cell, theme, default_bg, minimum_contrast);
            }
            if combined_selected != row_styles[wide_idx + 1].selected {
                let mut tail_cell = row.cells[wide_idx + 1].clone();
                tail_cell.flags.selected = combined_selected;
                row_styles[wide_idx + 1] =
                    compute_pre_cursor_style(&tail_cell, theme, default_bg, minimum_contrast);
            }
            wide_idx += 2;
        } else {
            wide_idx += 1;
        }
    }

    let ctx = TerminalRowEmitCtx {
        row,
        row_styles,
        grid,
        y0_px,
        tf_scale,
        palette,
        default_bg,
        cursor_rgb,
        cursor_text_rgb,
        cursor_alpha,
        cursor_row_active,
        solid_block_cursor,
        cursor_head_col,
        cursor_span,
        cursor_end_col,
        minimum_contrast,
        hovered_spans,
        hovered_clickable,
    };

    let s = grid.scale;
    let single_cw = grid.cell_w_px / s;
    let single_ch = grid.cell_h_px / s;
    let cy = y0_px / s;

    let mut col_idx = 0usize;
    while col_idx < row.cells.len() {
        if !is_ligature_candidate(&row.cells[col_idx])
            || cell_is_hovered(row.y, col_idx as u16, hovered_spans)
        {
            emit_single_terminal_cell(&ctx, col_idx, bg_quads, glyphs);
            col_idx += 1;
            continue;
        }

        let start = col_idx;
        let base_style = row_styles[start];
        let mut end = start + 1;
        while end < row.cells.len()
            && is_ligature_candidate(&row.cells[end])
            && !cell_is_hovered(row.y, end as u16, hovered_spans)
            && row_styles[end] == base_style
        {
            end += 1;
        }
        let run_len = end - start;
        let cursor_overlaps = cursor_row_active
            && usize::from(cursor_head_col) < end
            && usize::from(cursor_end_col) > start;

        if (2..=4).contains(&run_len) && !cursor_overlaps {
            let mut grapheme: SmallVec<[char; 4]> = SmallVec::new();
            for idx in start..end {
                let cell = &row.cells[idx];
                let style = row_styles[idx];
                let x0_px = grid.origin_x_px + (idx as f32) * grid.cell_w_px;
                let cx = x0_px / s;
                if style.has_explicit_bg && style.eff_bg != default_bg {
                    bg_quads.push(QuadInstance {
                        x: cx,
                        y: cy,
                        w: single_cw,
                        h: single_ch,
                        color: style.eff_bg.to_f32_rgba(1.0),
                        radius: 0.0,
                    });
                }
                emit_cell_decorations(
                    cell,
                    x0_px,
                    y0_px,
                    grid.cell_w_px,
                    grid.cell_h_px,
                    s,
                    1,
                    style.eff_fg,
                    bg_quads,
                );
                grapheme.push(cell.grapheme[0]);
            }
            let start_x0_px = grid.origin_x_px + (start as f32) * grid.cell_w_px;
            glyphs.push(GlyphRequest {
                x: start_x0_px / s,
                y: cy,
                grapheme,
                cell_span: run_len as u8,
                color: base_style.eff_fg.to_f32_rgba(1.0),
                bold: base_style.bold,
                italic: base_style.italic,
                scale: tf_scale,
                kind: GlyphKind::Ligature,
                draw_constraint_cells: run_len as u8,
                use_ui_font: false,
                target_height_pt: None,
            });
        } else {
            for idx in start..end {
                emit_single_terminal_cell(&ctx, idx, bg_quads, glyphs);
            }
        }
        col_idx = end;
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_terminal_grid(
    frame: &RenderFrame,
    vp: RectF,
    tf: &ViewportTransform,
    grid: SnappedGrid,
    theme: &GhosttyTheme,
    palette: &ChromePalette,
    default_fg: Rgb,
    default_bg: Rgb,
    focused: bool,
    cursor_alpha: f32,
    preedit: Option<&str>,
    minimum_contrast: f32,
    hovered_spans: &[CellSpan],
    hovered_clickable: bool,
    bg_quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
    terminal_overlay_quads: &mut Vec<QuadInstance>,
    overlay_quads: &mut Vec<QuadInstance>,
    overlay_glyphs: &mut Vec<GlyphRequest>,
) -> Option<RectF> {
    if tf.cell_w * tf.scale <= 0.0 || tf.cell_h * tf.scale <= 0.0 {
        return None;
    }

    let s = grid.scale;
    // `grid.scroll_offset_px` is already rounded once to an integer physical pixel offset in
    // `build_scene_with_opts`; adding it once here keeps overscan_above (virtual row -1),
    // rows_data (0..rows), overscan_below (virtual row rows), and cursor overlays 100% seam-free.
    let base_y_px = grid.origin_y_px + grid.scroll_offset_px;
    let cursor = frame.cursor;
    let show_cursor = cursor.visible
        && cursor.viewport_visible
        && cursor.col < frame.cols
        && cursor.row < frame.rows;
    let cursor_rgb = frame
        .cursor_color
        .map(vt_to_core_rgb)
        .or(theme.cursor_color)
        .unwrap_or(default_fg);
    let cursor_text_rgb = theme.cursor_text.unwrap_or(default_bg);
    // Unfocused windows always render a static full-alpha hollow block cursor.
    let effective_cursor_alpha = if focused { cursor_alpha } else { 1.0 };
    let solid_block_cursor =
        show_cursor && focused && cursor.style == CursorStyle::Block && effective_cursor_alpha > 0.01;

    let cursor_head_col = if cursor.wide_tail && cursor.col > 0 {
        cursor.col - 1
    } else {
        cursor.col
    };
    let cursor_span = if show_cursor {
        frame
            .rows_data
            .get(usize::from(cursor.row))
            .filter(|r| r.y == cursor.row)
            .or_else(|| frame.rows_data.iter().find(|r| r.y == cursor.row))
            .and_then(|r| r.cells.get(usize::from(cursor_head_col)))
            .map_or(1, |c| c.cell_span.max(1))
    } else {
        1
    };
    let cursor_end_col = cursor_head_col.saturating_add(u16::from(cursor_span));

    let mut row_styles: Vec<PreCursorCellStyle> = Vec::with_capacity(usize::from(frame.cols));
    let single_cw = grid.cell_w_px / s;
    let single_ch = grid.cell_h_px / s;

    // Overscan row above viewport (virtual row -1) revealed when content shifts downward (`> 0`).
    if grid.scroll_offset_px > 0.0
        && let Some(above) = &frame.overscan_above
    {
        let y0_px = base_y_px - grid.cell_h_px;
        emit_terminal_row(
            above,
            y0_px,
            grid,
            tf.scale,
            theme,
            palette,
            default_bg,
            cursor_rgb,
            cursor_text_rgb,
            effective_cursor_alpha,
            false,
            false,
            cursor_head_col,
            cursor_span,
            cursor_end_col,
            minimum_contrast,
            &[],
            false,
            &mut row_styles,
            bg_quads,
            glyphs,
        );
    }

    for row in &frame.rows_data {
        let y0_px = base_y_px + f32::from(row.y) * grid.cell_h_px;
        let cursor_row_active = show_cursor && cursor.row == row.y;
        emit_terminal_row(
            row,
            y0_px,
            grid,
            tf.scale,
            theme,
            palette,
            default_bg,
            cursor_rgb,
            cursor_text_rgb,
            effective_cursor_alpha,
            cursor_row_active,
            solid_block_cursor,
            cursor_head_col,
            cursor_span,
            cursor_end_col,
            minimum_contrast,
            hovered_spans,
            hovered_clickable,
            &mut row_styles,
            bg_quads,
            glyphs,
        );
    }

    // Overscan row below viewport (virtual row `rows`) revealed when content shifts upward (`< 0`).
    if grid.scroll_offset_px < 0.0
        && let Some(below) = &frame.overscan_below
    {
        let y0_px = base_y_px + f32::from(frame.rows) * grid.cell_h_px;
        emit_terminal_row(
            below,
            y0_px,
            grid,
            tf.scale,
            theme,
            palette,
            default_bg,
            cursor_rgb,
            cursor_text_rgb,
            effective_cursor_alpha,
            false,
            false,
            cursor_head_col,
            cursor_span,
            cursor_end_col,
            minimum_contrast,
            &[],
            false,
            &mut row_styles,
            bg_quads,
            glyphs,
        );
    }

    // Layers 1 & 3 of 3-layer link hover highlight (emitted after cell backgrounds so opaque
    // row quads stay contiguous and translucent pills tint both default and explicit cell bgs,
    // aligned to `base_y_px` and clipped by `terminal_clip_rect`).
    if !hovered_spans.is_empty() {
        let pill_alpha = if hovered_clickable { 0.22 } else { 0.14 };
        let pill_color = palette.accent.to_f32_rgba(pill_alpha);
        let base_ul_h_px = (grid.cell_h_px / 14.0).round().max(1.0);
        let ul_h_px = base_ul_h_px + if hovered_clickable { 1.0 } else { 0.0 };
        let ul_color = palette.accent.to_f32_rgba(0.95);
        let upper_ul_color = palette
            .accent
            .to_f32_rgba(if hovered_clickable { 0.85 } else { 0.70 });

        for span in hovered_spans {
            if span.col_end <= span.col_start {
                continue;
            }
            let x0_px = grid.origin_x_px + f32::from(span.col_start) * grid.cell_w_px;
            let row_top_px = base_y_px + f32::from(span.row) * grid.cell_h_px;
            let w_px = f32::from(span.col_end - span.col_start) * grid.cell_w_px;

            // Layer 1: Accent translucent background pill behind glyphs.
            bg_quads.push(QuadInstance {
                x: x0_px / s,
                y: row_top_px / s,
                w: w_px / s,
                h: single_ch,
                color: pill_color,
                radius: 2.0,
            });

            // Layer 3: Thickened accent underline (upgraded to double-line when cells already
            // carry an SGR underline so underlined file paths visibly light up on hover).
            let y_main_px = (row_top_px + grid.cell_h_px - ul_h_px - 1.0).max(row_top_px);
            terminal_overlay_quads.push(QuadInstance {
                x: x0_px / s,
                y: y_main_px / s,
                w: w_px / s,
                h: ul_h_px / s,
                color: ul_color,
                radius: 0.0,
            });

            let has_sgr_underline = frame
                .rows_data
                .get(usize::from(span.row))
                .filter(|r| r.y == span.row)
                .or_else(|| frame.rows_data.iter().find(|r| r.y == span.row))
                .is_some_and(|row| {
                    let c_start = usize::from(span.col_start).min(row.cells.len());
                    let c_end = usize::from(span.col_end).min(row.cells.len());
                    row.cells[c_start..c_end]
                        .iter()
                        .any(|c| c.flags.underline != UnderlineStyle::None)
                });
            if has_sgr_underline {
                let y_second_px = (y_main_px - 2.0 * base_ul_h_px).max(row_top_px);
                terminal_overlay_quads.push(QuadInstance {
                    x: x0_px / s,
                    y: y_second_px / s,
                    w: w_px / s,
                    h: base_ul_h_px / s,
                    color: upper_ul_color,
                    radius: 0.0,
                });
            }
        }
    }

    let mut term_ime_rect = if show_cursor {
        Some(RectF::new(
            (grid.origin_x_px + f32::from(cursor_head_col) * grid.cell_w_px) / s,
            (base_y_px + f32::from(cursor.row) * grid.cell_h_px) / s,
            single_cw,
            single_ch,
        ))
    } else {
        Some(RectF::new(
            grid.origin_x_px / s,
            base_y_px / s,
            single_cw,
            single_ch,
        ))
    };

    // Non-block or unfocused cursor overlays (Bar / Underline / Hollow Block), drawn in Pass 2.5
    // under `terminal_clip_rect` so smooth-scrolled cursors never bleed into the TopBar.
    if show_cursor && !solid_block_cursor && effective_cursor_alpha > 0.01 {
        let cx_px = grid.origin_x_px + f32::from(cursor_head_col) * grid.cell_w_px;
        let cy_px = base_y_px + f32::from(cursor.row) * grid.cell_h_px;
        let cur_w_px = grid.cell_w_px * f32::from(cursor_span);
        let cx = cx_px / s;
        let cy = cy_px / s;
        let cur_w = cur_w_px / s;
        let color = cursor_rgb.to_f32_rgba(effective_cursor_alpha);
        let stroke_px = (tf.scale * s).round().max(1.0);
        let stroke = stroke_px / s;

        let effective_style = if !focused {
            CursorStyle::BlockHollow
        } else {
            cursor.style
        };

        match effective_style {
            CursorStyle::BlockHollow | CursorStyle::Block => {
                terminal_overlay_quads.push(QuadInstance {
                    x: cx,
                    y: cy,
                    w: cur_w,
                    h: stroke,
                    color,
                    radius: 0.0,
                });
                terminal_overlay_quads.push(QuadInstance {
                    x: cx,
                    y: (cy_px + (grid.cell_h_px - stroke_px).max(0.0)) / s,
                    w: cur_w,
                    h: stroke,
                    color,
                    radius: 0.0,
                });
                terminal_overlay_quads.push(QuadInstance {
                    x: cx,
                    y: cy,
                    w: stroke,
                    h: single_ch,
                    color,
                    radius: 0.0,
                });
                terminal_overlay_quads.push(QuadInstance {
                    x: (cx_px + (cur_w_px - stroke_px).max(0.0)) / s,
                    y: cy,
                    w: stroke,
                    h: single_ch,
                    color,
                    radius: 0.0,
                });
            }
            CursorStyle::Bar => {
                let bar_w_px = (2.0 * tf.scale * s).round().max(1.0);
                terminal_overlay_quads.push(QuadInstance {
                    x: cx,
                    y: cy,
                    w: bar_w_px / s,
                    h: single_ch,
                    color,
                    radius: 0.0,
                });
            }
            CursorStyle::Underline => {
                let ul_h_px = (2.0 * tf.scale * s).round().max(1.0);
                terminal_overlay_quads.push(QuadInstance {
                    x: cx,
                    y: (cy_px + (grid.cell_h_px - ul_h_px).max(0.0)) / s,
                    w: cur_w,
                    h: ul_h_px / s,
                    color,
                    radius: 0.0,
                });
            }
        }
    }

    // IME preedit overlay at cursor position
    if let Some(text) = preedit
        && !text.is_empty()
    {
        let base_col = if show_cursor { cursor_head_col } else { 0 };
        let base_row = if show_cursor { cursor.row } else { 0 };
        let mut total_span = 0usize;
        for ch in text.chars() {
            total_span += if is_wide_ui_char(ch) { 2 } else { 1 };
        }
        let box_w_px = (total_span.max(1) as f32) * grid.cell_w_px;
        let vp_right_px = (vp.right() * s).round();
        let max_x_px = (vp_right_px - box_w_px).max(grid.origin_x_px);
        let px_px = (grid.origin_x_px + f32::from(base_col) * grid.cell_w_px).min(max_x_px);
        let py_px = base_y_px + f32::from(base_row) * grid.cell_h_px;
        let px = px_px / s;
        let py = py_px / s;
        let box_w = box_w_px / s;

        overlay_quads.push(QuadInstance {
            x: px,
            y: py,
            w: box_w,
            h: single_ch,
            color: default_bg.to_f32_rgba(0.96),
            radius: 2.0,
        });
        let ul_h_px = (1.5 * tf.scale * s).round().max(1.0);
        overlay_quads.push(QuadInstance {
            x: px,
            y: (py_px + (grid.cell_h_px - ul_h_px).max(0.0)) / s,
            w: box_w,
            h: ul_h_px / s,
            color: default_fg.to_f32_rgba(0.9),
            radius: 0.0,
        });

        let mut gx_px = px_px;
        for ch in text.chars() {
            let span = if is_wide_ui_char(ch) { 2u8 } else { 1u8 };
            let mut g = SmallVec::new();
            g.push(ch);
            overlay_glyphs.push(GlyphRequest::text(
                gx_px / s,
                py,
                g,
                span,
                default_fg.to_f32_rgba(1.0),
                false,
                false,
                tf.scale,
            ));
            gx_px += f32::from(span) * grid.cell_w_px;
        }
        term_ime_rect = Some(RectF::new(px, py, box_w, single_ch));
    }

    term_ime_rect
}

#[allow(clippy::too_many_arguments)]
fn emit_cell_decorations(
    cell: &dorat_vt::RenderCell,
    x0_px: f32,
    y0_px: f32,
    span_w_px: f32,
    cell_h_px: f32,
    scale: f32,
    span_u8: u8,
    eff_fg: Rgb,
    bg_quads: &mut Vec<QuadInstance>,
) {
    let thickness_px = (cell_h_px / 14.0).round().max(1.0);
    let cx = x0_px / scale;
    let cy = y0_px / scale;
    let span_w = span_w_px / scale;
    let thickness = thickness_px / scale;

    if cell.flags.overline {
        bg_quads.push(QuadInstance {
            x: cx,
            y: cy,
            w: span_w,
            h: thickness,
            color: eff_fg.to_f32_rgba(1.0),
            radius: 0.0,
        });
    }

    if cell.flags.strikethrough {
        let strike_y_px = (y0_px + (cell_h_px * 0.48).round()).min(y0_px + cell_h_px - thickness_px);
        bg_quads.push(QuadInstance {
            x: cx,
            y: strike_y_px / scale,
            w: span_w,
            h: thickness,
            color: eff_fg.to_f32_rgba(1.0),
            radius: 0.0,
        });
    }

    if cell.flags.underline != UnderlineStyle::None {
        let ul_rgb = cell.underline_color.map(vt_to_core_rgb).unwrap_or(eff_fg);
        let ul_color = ul_rgb.to_f32_rgba(1.0);
        let base_y_px = y0_px + (cell_h_px - thickness_px - 1.0).max(0.0);

        match cell.flags.underline {
            UnderlineStyle::None => {}
            UnderlineStyle::Single => {
                bg_quads.push(QuadInstance {
                    x: cx,
                    y: base_y_px / scale,
                    w: span_w,
                    h: thickness,
                    color: ul_color,
                    radius: 0.0,
                });
            }
            UnderlineStyle::Double => {
                let y1_px = (base_y_px - thickness_px).max(y0_px);
                let y2_px = (y1_px + thickness_px * 2.0).min(y0_px + cell_h_px - thickness_px);
                bg_quads.push(QuadInstance {
                    x: cx,
                    y: y1_px / scale,
                    w: span_w,
                    h: thickness,
                    color: ul_color,
                    radius: 0.0,
                });
                bg_quads.push(QuadInstance {
                    x: cx,
                    y: y2_px / scale,
                    w: span_w,
                    h: thickness,
                    color: ul_color,
                    radius: 0.0,
                });
            }
            UnderlineStyle::Dotted => {
                let pitch_px = (thickness_px * 2.0).max(2.0);
                let mut ox_px = 0.0;
                while ox_px + thickness_px <= span_w_px {
                    bg_quads.push(QuadInstance {
                        x: (x0_px + ox_px) / scale,
                        y: base_y_px / scale,
                        w: thickness,
                        h: thickness,
                        color: ul_color,
                        radius: 0.0,
                    });
                    ox_px += pitch_px;
                }
            }
            UnderlineStyle::Dashed => {
                let sp = usize::from(span_u8.max(1));
                let seg_w_px = span_w_px / sp as f32;
                let dash_w_px = (seg_w_px * 0.6).max(1.0);
                for k in 0..sp {
                    bg_quads.push(QuadInstance {
                        x: (x0_px + k as f32 * seg_w_px) / scale,
                        y: base_y_px / scale,
                        w: dash_w_px / scale,
                        h: thickness,
                        color: ul_color,
                        radius: 0.0,
                    });
                }
            }
            UnderlineStyle::Curly => {
                let cycles = f32::from(span_u8.max(1));
                let steps = (span_w_px.round() as usize).clamp(4, 32);
                let step_w_px = span_w_px / steps as f32;
                let amp_px = (thickness_px * 1.1).min(cell_h_px * 0.12);
                let center_y_px = (base_y_px - amp_px * 0.5).max(y0_px);
                for i in 0..steps {
                    let phase =
                        (i as f32 + 0.5) / (steps as f32) * cycles * std::f32::consts::TAU;
                    let wy_px = (center_y_px + phase.sin() * amp_px)
                        .clamp(y0_px, (y0_px + cell_h_px - thickness_px).max(y0_px));
                    bg_quads.push(QuadInstance {
                        x: (x0_px + i as f32 * step_w_px) / scale,
                        y: wy_px / scale,
                        w: step_w_px.max(1.0) / scale,
                        h: thickness,
                        color: ul_color,
                        radius: 0.0,
                    });
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_chrome(
    chrome: &ChromeLayout,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    status_anim_elapsed_ms: u64,
    status_anim_scale: u64,
    overlay_quads: &mut Vec<QuadInstance>,
    overlay_ui_texts: &mut Vec<UiTextRun>,
    overlay_icons: &mut Vec<IconInstance>,
    overlay_layers: &mut Vec<OverlayLayer>,
    ime_cursor_rect: &mut Option<RectF>,
) {
    // Top bar background + bottom 1px divider
    overlay_quads.push(QuadInstance {
        x: chrome.topbar_rect.x,
        y: chrome.topbar_rect.y,
        w: chrome.topbar_rect.w,
        h: chrome.topbar_rect.h,
        color: palette.bar_bg.to_f32_rgba(1.0),
        radius: 0.0,
    });
    overlay_quads.push(QuadInstance {
        x: chrome.topbar_rect.x,
        y: (chrome.topbar_rect.bottom() - 1.0).max(0.0),
        w: chrome.topbar_rect.w,
        h: 1.0,
        color: palette.border.to_f32_rgba(0.7),
        radius: 0.0,
    });

    const TOPBAR_ACTION_ICON_SZ: f32 = 18.0;

    emit_topbar_atlas_button(
        &chrome.workspace_button,
        palette,
        5.0,
        20.0,
        overlay_quads,
        overlay_icons,
    );
    emit_topbar_atlas_button(
        &chrome.settings_button,
        palette,
        5.0,
        TOPBAR_ACTION_ICON_SZ,
        overlay_quads,
        overlay_icons,
    );

    for tab in &chrome.tabs {
        if let Some(inline) = &chrome.inline_tab_rename
            && inline.tab_id == tab.tab_id
        {
            let mut layer = OverlayLayer {
                clip_rect: Some(tab.rect),
                ..OverlayLayer::default()
            };
            let caret = emit_text_field(
                tab.rect,
                &inline.field,
                true,
                palette,
                ui,
                &mut layer.quads,
                &mut layer.ui_texts,
            );
            *ime_cursor_rect = Some(caret);
            overlay_layers.push(layer);
            continue;
        }

        if tab.active {
            overlay_quads.push(QuadInstance {
                x: tab.rect.x - 1.0,
                y: tab.rect.y - 1.0,
                w: tab.rect.w + 2.0,
                h: tab.rect.h + 2.0,
                color: palette.border.to_f32_rgba(0.45),
                radius: 6.5,
            });
            overlay_quads.push(QuadInstance {
                x: tab.rect.x,
                y: tab.rect.y,
                w: tab.rect.w,
                h: tab.rect.h,
                color: palette.tab_active_bg.to_f32_rgba(1.0),
                radius: 5.5,
            });
            overlay_quads.push(QuadInstance {
                x: tab.rect.x + 6.0,
                y: (tab.rect.bottom() - 2.0).max(tab.rect.y),
                w: (tab.rect.w - 12.0).max(0.0),
                h: 2.0,
                color: palette.accent.to_f32_rgba(1.0),
                radius: 1.0,
            });
        } else {
            overlay_quads.push(QuadInstance {
                x: tab.rect.x,
                y: tab.rect.y,
                w: tab.rect.w,
                h: tab.rect.h,
                color: palette.tab_hover_bg.to_f32_rgba(0.14),
                radius: 5.5,
            });
        }

        let mut text_x = tab.rect.x + 8.0;
        if let Some(frame_idx) = TabStatusIcon::resolve(tab.agent_status, &tab.runtime_status)
            .and_then(|icon| {
                tab_status_anim_frame_at_elapsed_scaled(
                    icon,
                    status_anim_elapsed_ms,
                    status_anim_scale,
                )
            })
        {
            // Match the 20x20 pt workspace icon size in the 26pt tab/topbar row.
            let max_icon_sz = 20.0_f32.min((tab.rect.h - 4.0).max(0.0));
            let (icon_x, icon_sz) = if tab.rect.w < 44.0 {
                let ix = tab.rect.x + 2.0;
                let sz = (tab.close_rect.x - ix - 1.0).clamp(0.0, max_icon_sz);
                (ix, sz)
            } else {
                let ix = tab.rect.x + 4.0;
                let sz = max_icon_sz.min((tab.close_rect.x - ix - 1.0).max(0.0));
                (ix, sz)
            };
            if icon_sz > 0.0 {
                overlay_icons.push(IconInstance {
                    x: icon_x,
                    y: tab.rect.y + (tab.rect.h - icon_sz) * 0.5,
                    w: icon_sz,
                    h: icon_sz,
                    icon_index: frame_idx,
                    alpha: 1.0,
                    atlas: IconAtlasKind::Status,
                });
            }
            text_x = icon_x + icon_sz + 4.0;
        } else if tab.exited_abnormal || tab.attention {
            let dot_color = if tab.exited_abnormal {
                palette.danger
            } else {
                palette.accent
            };
            overlay_quads.push(QuadInstance {
                x: text_x,
                y: tab.rect.y + (tab.rect.h - 6.0) * 0.5,
                w: 6.0,
                h: 6.0,
                color: dot_color.to_f32_rgba(1.0),
                radius: 3.0,
            });
            text_x += 10.0;
        }

        let text_max_w = (tab.close_rect.x - text_x - 4.0).max(0.0);
        let text_color = if tab.active {
            palette.fg
        } else {
            palette.fg_muted
        };
        emit_ui_text(
            &tab.title,
            text_x,
            center_ui_text_y(tab.rect, ui.cell_h, 0.9),
            text_max_w,
            text_color.to_f32_rgba(1.0),
            tab.active,
            0.9,
            ui,
            overlay_ui_texts,
        );

        // Close button rendered via Macintosh UI SVG atlas (`UiIconId::Close`),
        // matching the settings and new-tab button icon size (`TOPBAR_ACTION_ICON_SZ`).
        let close_sz = TOPBAR_ACTION_ICON_SZ
            .min(tab.close_rect.w)
            .min(tab.close_rect.h);
        if close_sz > 0.0 {
            overlay_icons.push(IconInstance {
                x: tab.close_rect.x + (tab.close_rect.w - close_sz) * 0.5,
                y: tab.close_rect.y + (tab.close_rect.h - close_sz) * 0.5,
                w: close_sz,
                h: close_sz,
                icon_index: UiIconId::Close.index(),
                alpha: if tab.active { 0.95 } else { 0.72 },
                atlas: IconAtlasKind::Ui,
            });
        }
    }

    emit_topbar_atlas_button(
        &chrome.new_tab_button,
        palette,
        5.0,
        TOPBAR_ACTION_ICON_SZ,
        overlay_quads,
        overlay_icons,
    );

    if let Some(btn) = &chrome.caption_min {
        emit_caption_button(btn, palette, ui, overlay_quads, overlay_ui_texts);
    }
    if let Some(btn) = &chrome.caption_max {
        emit_caption_button(btn, palette, ui, overlay_quads, overlay_ui_texts);
    }
    if let Some(btn) = &chrome.caption_close {
        emit_caption_button(btn, palette, ui, overlay_quads, overlay_ui_texts);
    }

    // Abnormal exit banner
    if let Some(banner) = &chrome.exit_banner {
        overlay_quads.push(QuadInstance {
            x: banner.rect.x,
            y: banner.rect.y,
            w: banner.rect.w,
            h: banner.rect.h,
            color: palette.danger.to_f32_rgba(0.18),
            radius: 0.0,
        });
        overlay_quads.push(QuadInstance {
            x: banner.rect.x,
            y: (banner.rect.bottom() - 1.0).max(banner.rect.y),
            w: banner.rect.w,
            h: 1.0,
            color: palette.danger.to_f32_rgba(0.55),
            radius: 0.0,
        });
        emit_ui_text(
            &banner.message,
            banner.rect.x + 12.0,
            center_ui_text_y(banner.rect, ui.cell_h, 0.9),
            (banner.restart_button.rect.x - banner.rect.x - 20.0).max(0.0),
            palette.fg.to_f32_rgba(1.0),
            false,
            0.9,
            ui,
            overlay_ui_texts,
        );
        emit_button(
            &banner.restart_button,
            palette,
            4.0,
            ui,
            overlay_quads,
            overlay_ui_texts,
            overlay_icons,
        );
    }

    // Empty workspace state
    if let Some(empty) = &chrome.empty_state {
        let msg_w = ui.font_metrics.measure_text(&empty.message, false, 0.95);
        let msg_x = (chrome.terminal_viewport.x + (chrome.terminal_viewport.w - msg_w) * 0.5)
            .max(12.0);
        let msg_y = (empty.new_tab_button.rect.y - (ui.cell_h + 10.5).max(26.0))
            .max(chrome.terminal_viewport.y + 8.0);
        emit_ui_text(
            &empty.message,
            msg_x,
            msg_y,
            (chrome.terminal_viewport.w - 24.0).max(0.0),
            palette.fg_muted.to_f32_rgba(1.0),
            false,
            0.95,
            ui,
            overlay_ui_texts,
        );
        emit_button(
            &empty.new_tab_button,
            palette,
            6.0,
            ui,
            overlay_quads,
            overlay_ui_texts,
            overlay_icons,
        );
    }

    // Popover panel (Workspace popover, SSH popover, or legacy Settings popover)
    if let Some(pop) = &chrome.popover {
        let mut pop_layer = OverlayLayer::default();
        pop_layer.quads.push(QuadInstance {
            x: pop.rect.x - 1.0,
            y: pop.rect.y - 1.0,
            w: pop.rect.w + 2.0,
            h: pop.rect.h + 2.0,
            color: palette.border.to_f32_rgba(0.85),
            radius: 9.0,
        });
        pop_layer.quads.push(QuadInstance {
            x: pop.rect.x,
            y: pop.rect.y,
            w: pop.rect.w,
            h: pop.rect.h,
            color: palette.popover_bg.to_f32_rgba(0.98),
            radius: 8.0,
        });
        emit_ui_text(
            &pop.title,
            pop.rect.x + 12.0,
            pop.rect.y + 8.0,
            (pop.rect.w - 24.0).max(0.0),
            palette.fg.to_f32_rgba(1.0),
            true,
            0.95,
            ui,
            &mut pop_layer.ui_texts,
        );
        let notice_step = (ui.cell_h * 0.82 + 5.0).round().max(18.0);
        let mut ny = pop.rect.y + (ui.cell_h + 12.5).round().max(28.0);
        for notice in &pop.notices {
            emit_ui_text(
                notice,
                pop.rect.x + 12.0,
                ny,
                (pop.rect.w - 24.0).max(0.0),
                palette.fg_muted.to_f32_rgba(1.0),
                false,
                0.82,
                ui,
                &mut pop_layer.ui_texts,
            );
            ny += notice_step;
        }
        for item in &pop.items {
            emit_button(
                item,
                palette,
                5.0,
                ui,
                &mut pop_layer.quads,
                &mut pop_layer.ui_texts,
                &mut pop_layer.icons,
            );
        }
        overlay_layers.push(pop_layer);
    }
}

fn emit_modal(
    modal: &ModalLayout,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    win_w: f32,
    win_h: f32,
    overlay_layers: &mut Vec<OverlayLayer>,
    ime_cursor_rect: &mut Option<RectF>,
) {
    let mut base = OverlayLayer {
        clip_rect: None,
        ..OverlayLayer::default()
    };

    // Dimmed fullscreen backdrop
    if win_w > 0.0 && win_h > 0.0 {
        base.quads.push(QuadInstance {
            x: 0.0,
            y: 0.0,
            w: win_w,
            h: win_h,
            color: [0.0, 0.0, 0.0, 0.48],
            radius: 0.0,
        });
    }

    let r = modal.modal_rect;
    if r.w <= 0.0 || r.h <= 0.0 {
        overlay_layers.push(base);
        return;
    }

    // Modal outer border + main surface
    base.quads.push(QuadInstance {
        x: r.x - 1.0,
        y: r.y - 1.0,
        w: r.w + 2.0,
        h: r.h + 2.0,
        color: palette.border.to_f32_rgba(0.9),
        radius: 11.0,
    });
    base.quads.push(QuadInstance {
        x: r.x,
        y: r.y,
        w: r.w,
        h: r.h,
        color: palette.popover_bg.to_f32_rgba(0.99),
        radius: 10.0,
    });

    // Optional macOS sidebar strip
    if let Some(sb) = modal.sidebar_rect {
        base.quads.push(QuadInstance {
            x: sb.x,
            y: sb.y,
            w: sb.w,
            h: sb.h,
            color: palette.bar_bg.to_f32_rgba(0.75),
            radius: 0.0,
        });
        base.quads.push(QuadInstance {
            x: sb.right() - 1.0,
            y: sb.y,
            w: 1.0,
            h: sb.h,
            color: palette.border.to_f32_rgba(0.55),
            radius: 0.0,
        });
    }

    // Modal header title + divider
    let header_h = UiMetrics::from_font_size(ui.font_size).header_h.min(r.h);
    let header_rect = RectF::new(r.x, r.y, r.w, header_h);
    emit_ui_text(
        &modal.title,
        r.x + 12.0,
        center_ui_text_y(header_rect, ui.cell_h, 0.96),
        (r.w - 48.0).max(0.0),
        palette.fg.to_f32_rgba(1.0),
        true,
        0.96,
        ui,
        &mut base.ui_texts,
    );
    base.quads.push(QuadInstance {
        x: r.x,
        y: (r.y + header_h - 1.0).max(r.y),
        w: r.w,
        h: 1.0,
        color: palette.border.to_f32_rgba(0.5),
        radius: 0.0,
    });

    if let Some(close) = &modal.close_button {
        emit_modal_button(
            close,
            palette,
            ui,
            &mut base.quads,
            &mut base.ui_texts,
            &mut base.icons,
        );
    }

    for card in &modal.static_cards {
        emit_section_card(card, palette, ui, &mut base.quads, &mut base.ui_texts);
    }
    for bar in &modal.static_progress_bars {
        emit_modal_progress_bar(bar, palette, &mut base.quads);
    }
    for lbl in &modal.static_labels {
        emit_modal_label(lbl, palette, ui, &mut base.ui_texts);
    }
    for btn in &modal.static_buttons {
        emit_modal_button(
            btn,
            palette,
            ui,
            &mut base.quads,
            &mut base.ui_texts,
            &mut base.icons,
        );
    }
    for tf in &modal.static_fields {
        let caret = emit_modal_text_field(
            tf,
            palette,
            ui,
            &mut base.quads,
            &mut base.ui_texts,
            &mut base.icons,
        );
        if tf.focused {
            *ime_cursor_rect = Some(caret);
        }
    }

    overlay_layers.push(base);

    // Hardware-scissored scrollable viewport layer!
    if let Some(vp) = modal.scroll_viewport
        && vp.w > 0.0
        && vp.h > 0.0
    {
        let mut scroll_layer = OverlayLayer {
            clip_rect: Some(vp),
            ..OverlayLayer::default()
        };

        for card in &modal.scroll_cards {
            emit_section_card(
                card,
                palette,
                ui,
                &mut scroll_layer.quads,
                &mut scroll_layer.ui_texts,
            );
        }
        for bar in &modal.scroll_progress_bars {
            emit_modal_progress_bar(bar, palette, &mut scroll_layer.quads);
        }
        for lbl in &modal.scroll_labels {
            let lbl_h = (ui.cell_h * lbl.scale + 8.0).max(24.0);
            if lbl.y > vp.bottom() + 2.0 || (lbl.y + lbl_h) < vp.y - 2.0 {
                continue;
            }
            emit_modal_label(lbl, palette, ui, &mut scroll_layer.ui_texts);
        }
        for btn in &modal.scroll_buttons {
            if btn.rect.y > vp.bottom() + 2.0 || btn.rect.bottom() < vp.y - 2.0 {
                continue;
            }
            emit_modal_button(
                btn,
                palette,
                ui,
                &mut scroll_layer.quads,
                &mut scroll_layer.ui_texts,
                &mut scroll_layer.icons,
            );
        }
        for tf in &modal.scroll_fields {
            let caret = emit_modal_text_field(
                tf,
                palette,
                ui,
                &mut scroll_layer.quads,
                &mut scroll_layer.ui_texts,
                &mut scroll_layer.icons,
            );
            if tf.focused {
                let clamped_y = caret.y.clamp(vp.y, (vp.bottom() - caret.h).max(vp.y));
                *ime_cursor_rect = Some(RectF::new(caret.x, clamped_y, caret.w, caret.h));
            }
        }
        for sw in &modal.scroll_swatches {
            if sw.rect.y > vp.bottom() + 2.0 || sw.rect.bottom() < vp.y - 2.0 {
                continue;
            }
            emit_swatch_card(
                sw,
                palette,
                ui,
                &mut scroll_layer.quads,
                &mut scroll_layer.ui_texts,
            );
        }
        for fr in &modal.scroll_font_rows {
            if fr.rect.y > vp.bottom() + 2.0 || fr.rect.bottom() < vp.y - 2.0 {
                continue;
            }
            emit_font_row(
                fr,
                palette,
                ui,
                &mut scroll_layer.quads,
                &mut scroll_layer.ui_texts,
            );
        }
        for tile in &modal.scroll_icon_tiles {
            if tile.rect.y > vp.bottom() + 2.0 || tile.rect.bottom() < vp.y - 2.0 {
                continue;
            }
            emit_modal_icon_tile(
                tile,
                palette,
                &mut scroll_layer.quads,
                &mut scroll_layer.icons,
            );
        }

        // Thin scrollbar track + thumb when content overflows viewport
        let max_scroll = modal.max_scroll();
        if max_scroll > 0.5 && vp.w >= 10.0 {
            let track_w = 5.0_f32;
            let track_x = vp.right() - track_w - 1.0;
            scroll_layer.quads.push(QuadInstance {
                x: track_x,
                y: vp.y + 2.0,
                w: track_w,
                h: (vp.h - 4.0).max(0.0),
                color: palette.border.to_f32_rgba(0.28),
                radius: 2.5,
            });
            let ratio = (vp.h / modal.scroll_content_h.max(1.0)).clamp(0.12, 1.0);
            let thumb_h = ((vp.h - 4.0) * ratio).max(16.0).min((vp.h - 4.0).max(0.0));
            let travel = ((vp.h - 4.0) - thumb_h).max(0.0);
            let frac = (modal.scroll_y / max_scroll).clamp(0.0, 1.0);
            scroll_layer.quads.push(QuadInstance {
                x: track_x,
                y: vp.y + 2.0 + travel * frac,
                w: track_w,
                h: thumb_h,
                color: palette.fg_muted.to_f32_rgba(0.65),
                radius: 2.5,
            });
        }

        overlay_layers.push(scroll_layer);
    }

    // Optional right-hand Font Browser live sample panel
    if let Some(pr) = modal.font_preview_rect
        && pr.w > 0.0
        && pr.h > 0.0
    {
        let mut preview_layer = OverlayLayer {
            clip_rect: Some(pr),
            ..OverlayLayer::default()
        };
        preview_layer.quads.push(QuadInstance {
            x: pr.x,
            y: pr.y,
            w: pr.w,
            h: pr.h,
            color: palette.bar_bg.to_f32_rgba(0.85),
            radius: 7.0,
        });
        let name = modal.font_preview_name.as_deref().unwrap_or("Monospace");
        let pad = 10.0_f32;
        let mw = (pr.w - pad * 2.0).max(0.0);
        emit_ui_text(
            &format!("{name} ({:.0}pt)", modal.font_preview_size),
            pr.x + pad,
            pr.y + 10.0,
            mw,
            palette.accent.to_f32_rgba(1.0),
            true,
            0.95,
            ui,
            &mut preview_layer.ui_texts,
        );
        let samples = [
            "fn dorat(n: usize) -> bool {",
            "  let ok = n != 0 && 0O1lI == 1;",
            "  println!(\"[] {} () => >= <=\");",
            "  // 中文混排终端字体预览 123456",
            "}",
        ];
        let header_step = (ui.cell_h * 0.95 + 18.0).max(36.0);
        let sample_step = if modal.font_preview_use_ui_font {
            (ui.cell_h * 0.92 + 5.0).max(20.0)
        } else {
            20.0
        };
        let mut sy = pr.y + header_step;
        for line in samples {
            if sy + sample_step * 0.75 > pr.bottom() {
                break;
            }
            if modal.font_preview_use_ui_font {
                emit_ui_text(
                    line,
                    pr.x + pad,
                    sy,
                    mw,
                    palette.fg.to_f32_rgba(1.0),
                    false,
                    0.92,
                    ui,
                    &mut preview_layer.ui_texts,
                );
            } else {
                emit_terminal_preview_text(
                    line,
                    pr.x + pad,
                    sy,
                    mw,
                    palette.fg.to_f32_rgba(1.0),
                    false,
                    0.92,
                    ui.term_ui_scale,
                    &mut preview_layer.glyphs,
                );
            }
            sy += sample_step;
        }
        overlay_layers.push(preview_layer);
    }
}

fn emit_context_menu_row(
    item: &ContextMenuItemLayout,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    layer: &mut OverlayLayer,
) {
    if item.hovered && item.enabled {
        layer.quads.push(QuadInstance {
            x: item.rect.x,
            y: item.rect.y,
            w: item.rect.w,
            h: item.rect.h,
            color: palette.accent.to_f32_rgba(0.28),
            radius: 5.0,
        });
    }
    let icon_base = match item.icon_atlas {
        IconAtlasKind::Workspace => 18.0_f32,
        _ => 16.0_f32,
    };
    let icon_sz = icon_base.min(item.rect.h);
    let icon_alpha = if item.enabled { 1.0 } else { 0.45 };
    layer.icons.push(IconInstance {
        x: item.rect.x + 8.0,
        y: item.rect.y + (item.rect.h - icon_sz) * 0.5,
        w: icon_sz,
        h: icon_sz,
        icon_index: item.icon_index,
        alpha: icon_alpha,
        atlas: item.icon_atlas,
    });
    let text_x = item.rect.x + 32.0;
    let trailing_reserve = if item.trailing_label.is_some() {
        20.0
    } else {
        6.0
    };
    let text_color = if item.enabled {
        palette.fg.to_f32_rgba(1.0)
    } else {
        palette.fg_muted.to_f32_rgba(0.75)
    };
    emit_ui_text(
        &item.label,
        text_x,
        center_ui_text_y(item.rect, ui.cell_h, 0.9),
        (item.rect.w - 32.0 - trailing_reserve).max(0.0),
        text_color,
        item.hovered && item.enabled,
        0.9,
        ui,
        &mut layer.ui_texts,
    );
    if let Some(ref trailing) = item.trailing_label {
        emit_ui_text(
            trailing,
            (item.rect.right() - 16.0).max(text_x),
            center_ui_text_y(item.rect, ui.cell_h, 0.9),
            14.0,
            palette.fg_muted.to_f32_rgba(if item.enabled { 0.9 } else { 0.7 }),
            false,
            0.9,
            ui,
            &mut layer.ui_texts,
        );
    }
}

fn emit_context_menu(
    menu: &ContextMenuLayout,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    overlay_layers: &mut Vec<OverlayLayer>,
) {
    if menu.rect.w <= 0.0 || menu.rect.h <= 0.0 {
        return;
    }
    let outer = RectF::new(
        (menu.rect.x - 1.0).max(0.0),
        (menu.rect.y - 1.0).max(0.0),
        menu.rect.w + 2.0,
        menu.rect.h + 2.0,
    );
    let mut layer = OverlayLayer {
        clip_rect: Some(outer),
        ..OverlayLayer::default()
    };
    layer.quads.push(QuadInstance {
        x: menu.rect.x - 1.0,
        y: menu.rect.y - 1.0,
        w: menu.rect.w + 2.0,
        h: menu.rect.h + 2.0,
        color: palette.border.to_f32_rgba(0.85),
        radius: 9.0,
    });
    layer.quads.push(QuadInstance {
        x: menu.rect.x,
        y: menu.rect.y,
        w: menu.rect.w,
        h: menu.rect.h,
        color: palette.popover_bg.to_f32_rgba(0.99),
        radius: 8.0,
    });
    for item in &menu.items {
        emit_context_menu_row(item, palette, ui, &mut layer);
    }
    overlay_layers.push(layer);

    if let Some(sub_rect) = menu.submenu_rect
        && sub_rect.w > 0.0
        && sub_rect.h > 0.0
    {
        let sub_outer = RectF::new(
            (sub_rect.x - 1.0).max(0.0),
            (sub_rect.y - 1.0).max(0.0),
            sub_rect.w + 2.0,
            sub_rect.h + 2.0,
        );
        let mut frame_layer = OverlayLayer {
            clip_rect: Some(sub_outer),
            ..OverlayLayer::default()
        };
        frame_layer.quads.push(QuadInstance {
            x: sub_rect.x - 1.0,
            y: sub_rect.y - 1.0,
            w: sub_rect.w + 2.0,
            h: sub_rect.h + 2.0,
            color: palette.border.to_f32_rgba(0.85),
            radius: 9.0,
        });
        frame_layer.quads.push(QuadInstance {
            x: sub_rect.x,
            y: sub_rect.y,
            w: sub_rect.w,
            h: sub_rect.h,
            color: palette.popover_bg.to_f32_rgba(0.99),
            radius: 8.0,
        });
        overlay_layers.push(frame_layer);

        let clip_inner = RectF::new(
            sub_rect.x + 2.0,
            sub_rect.y + 4.0,
            (sub_rect.w - 4.0).max(0.0),
            (sub_rect.h - 8.0).max(0.0),
        );
        let mut items_layer = OverlayLayer {
            clip_rect: Some(clip_inner),
            ..OverlayLayer::default()
        };
        for item in &menu.submenu_items {
            if item.rect.y > sub_rect.bottom() + 2.0 || item.rect.bottom() < sub_rect.y - 2.0 {
                continue;
            }
            emit_context_menu_row(item, palette, ui, &mut items_layer);
        }
        let max_scroll = menu.max_submenu_scroll();
        if max_scroll > 0.5 && sub_rect.w >= 16.0 {
            let track_w = 4.0_f32;
            let track_x = sub_rect.right() - track_w - 2.0;
            let track_h = (sub_rect.h - 8.0).max(0.0);
            let ratio = (sub_rect.h / menu.submenu_content_h.max(1.0)).clamp(0.15, 1.0);
            let thumb_h = (track_h * ratio).max(14.0).min(track_h);
            let travel = (track_h - thumb_h).max(0.0);
            let frac = (menu.submenu_scroll_y / max_scroll).clamp(0.0, 1.0);
            items_layer.quads.push(QuadInstance {
                x: track_x,
                y: sub_rect.y + 4.0 + travel * frac,
                w: track_w,
                h: thumb_h,
                color: palette.fg_muted.to_f32_rgba(0.6),
                radius: 2.0,
            });
        }
        overlay_layers.push(items_layer);
    }
}

fn emit_modal_progress_bar(
    bar: &ModalProgressBarVisual,
    palette: &ChromePalette,
    quads: &mut Vec<QuadInstance>,
) {
    if bar.rect.w <= 0.0 || bar.rect.h <= 0.0 {
        return;
    }
    let radius = (bar.rect.h * 0.5).min(4.0);
    quads.push(QuadInstance {
        x: bar.rect.x,
        y: bar.rect.y,
        w: bar.rect.w,
        h: bar.rect.h,
        color: palette.border.to_f32_rgba(0.38),
        radius,
    });
    let clamped = if bar.progress.is_finite() {
        bar.progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let fill_w = bar.rect.w * clamped;
    if fill_w > 0.5 {
        let fill_color = if bar.danger {
            palette.danger.to_f32_rgba(0.95)
        } else if bar.active {
            palette.accent.to_f32_rgba(0.95)
        } else {
            palette.fg_muted.to_f32_rgba(0.75)
        };
        quads.push(QuadInstance {
            x: bar.rect.x,
            y: bar.rect.y,
            w: fill_w,
            h: bar.rect.h,
            color: fill_color,
            radius,
        });
    }
}

fn emit_section_card(
    card: &ModalSectionCard,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    ui_texts: &mut Vec<UiTextRun>,
) {
    quads.push(QuadInstance {
        x: card.rect.x,
        y: card.rect.y,
        w: card.rect.w,
        h: card.rect.h,
        color: palette.bar_bg.to_f32_rgba(0.75),
        radius: 8.0,
    });
    if let Some(title) = &card.title {
        emit_ui_text(
            title,
            card.rect.x + 10.0,
            card.rect.y + 6.0,
            (card.rect.w - 20.0).max(0.0),
            palette.fg.to_f32_rgba(1.0),
            true,
            0.88,
            ui,
            ui_texts,
        );
    }
}

fn emit_modal_label(
    lbl: &ModalLabelVisual,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    ui_texts: &mut Vec<UiTextRun>,
) {
    let color = if lbl.danger {
        palette.danger.to_f32_rgba(1.0)
    } else if lbl.muted {
        palette.fg_muted.to_f32_rgba(0.95)
    } else {
        palette.fg.to_f32_rgba(1.0)
    };
    emit_ui_text(
        &lbl.text,
        lbl.x,
        lbl.y,
        lbl.max_w,
        color,
        lbl.bold,
        lbl.scale,
        ui,
        ui_texts,
    );
}

fn emit_modal_icon_tile(
    tile: &ModalIconTileVisual,
    palette: &ChromePalette,
    quads: &mut Vec<QuadInstance>,
    icons: &mut Vec<IconInstance>,
) {
    if tile.selected {
        quads.push(QuadInstance {
            x: tile.rect.x - 1.0,
            y: tile.rect.y - 1.0,
            w: tile.rect.w + 2.0,
            h: tile.rect.h + 2.0,
            color: palette.accent.to_f32_rgba(0.95),
            radius: 7.0,
        });
    }
    let bg = if tile.selected {
        palette.accent.to_f32_rgba(0.28)
    } else if tile.hovered {
        palette.tab_hover_bg.to_f32_rgba(0.75)
    } else {
        palette.tab_hover_bg.to_f32_rgba(0.32)
    };
    quads.push(QuadInstance {
        x: tile.rect.x,
        y: tile.rect.y,
        w: tile.rect.w,
        h: tile.rect.h,
        color: bg,
        radius: 6.0,
    });
    let sz = (tile.rect.w.min(tile.rect.h) - 10.0).clamp(16.0, 26.0);
    icons.push(IconInstance {
        x: tile.rect.x + (tile.rect.w - sz) * 0.5,
        y: tile.rect.y + (tile.rect.h - sz) * 0.5,
        w: sz,
        h: sz,
        icon_index: tile.icon_index,
        alpha: 1.0,
        atlas: IconAtlasKind::Workspace,
    });
}

fn emit_modal_button(
    btn: &ModalButtonVisual,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    ui_texts: &mut Vec<UiTextRun>,
    icons: &mut Vec<IconInstance>,
) {
    if let Some(checked) = btn.checkbox {
        if btn.hovered && btn.enabled {
            quads.push(QuadInstance {
                x: btn.rect.x,
                y: btn.rect.y,
                w: btn.rect.w,
                h: btn.rect.h,
                color: palette.tab_hover_bg.to_f32_rgba(0.32),
                radius: 5.0,
            });
        }
        let box_sz = (ui.cell_h * 0.9).clamp(14.0, 24.0).min(btn.rect.h.max(0.0));
        let box_x = btn.rect.x + 2.0;
        let box_y = btn.rect.y + (btn.rect.h - box_sz) * 0.5;
        let border_color = if !btn.enabled {
            palette.border.to_f32_rgba(0.45)
        } else if checked {
            palette.accent.to_f32_rgba(1.0)
        } else {
            palette.border.to_f32_rgba(0.85)
        };
        quads.push(QuadInstance {
            x: box_x,
            y: box_y,
            w: box_sz,
            h: box_sz,
            color: border_color,
            radius: 3.5,
        });
        let inner_color = if checked {
            palette.accent.to_f32_rgba(if btn.enabled { 0.95 } else { 0.5 })
        } else {
            palette.tab_active_bg.to_f32_rgba(1.0)
        };
        quads.push(QuadInstance {
            x: box_x + 1.0,
            y: box_y + 1.0,
            w: (box_sz - 2.0).max(0.0),
            h: (box_sz - 2.0).max(0.0),
            color: inner_color,
            radius: 2.5,
        });
        if checked && box_sz >= 10.0 {
            let ac = palette.accent.to_f32_rgba(1.0);
            let luma = 0.299 * ac[0] + 0.587 * ac[1] + 0.114 * ac[2];
            let check_fg = if luma > 0.55 {
                [0.08, 0.08, 0.10, 1.0]
            } else {
                [1.0, 1.0, 1.0, 1.0]
            };
            let check_scale = (box_sz / ui.cell_h.max(1.0) * 0.85).clamp(0.45, 0.9);
            let check_rect = RectF::new(box_x, box_y, box_sz, box_sz);
            emit_ui_text_no_ellipsis(
                "\u{2713}",
                box_x + 2.5,
                center_ui_text_y(check_rect, ui.cell_h, check_scale),
                box_sz,
                check_fg,
                true,
                check_scale,
                ui,
                ui_texts,
            );
        }
        let fg = if !btn.enabled {
            palette.fg_muted.to_f32_rgba(0.65)
        } else {
            palette.fg.to_f32_rgba(1.0)
        };
        let text_x = box_x + box_sz + 7.0;
        emit_ui_text(
            &btn.label,
            text_x,
            center_ui_text_y(btn.rect, ui.cell_h, 0.85),
            (btn.rect.right() - text_x - 4.0).max(0.0),
            fg,
            false,
            0.85,
            ui,
            ui_texts,
        );
        return;
    }

    let bg = if !btn.enabled {
        palette.tab_hover_bg.to_f32_rgba(0.20)
    } else if btn.danger {
        if btn.hovered {
            palette.danger.to_f32_rgba(0.35)
        } else {
            palette.danger.to_f32_rgba(0.22)
        }
    } else if btn.active {
        palette.accent.to_f32_rgba(0.28)
    } else if btn.hovered {
        palette.tab_hover_bg.to_f32_rgba(0.65)
    } else {
        palette.tab_hover_bg.to_f32_rgba(0.42)
    };

    quads.push(QuadInstance {
        x: btn.rect.x,
        y: btn.rect.y,
        w: btn.rect.w,
        h: btn.rect.h,
        color: bg,
        radius: 5.0,
    });

    let left_aligned = matches!(
        btn.target,
        crate::modals::ModalAction::SelectSettingsCategory(_)
            | crate::modals::ModalAction::ThemeBrowserSelectPreview(_)
            | crate::modals::ModalAction::FontBrowserSelectPreview(_)
            | crate::modals::ModalAction::StartRecordKeybinding(_)
    );
    let label_scale = 0.86_f32;
    let label_w = ui.font_metrics.measure_text(&btn.label, btn.active, label_scale);
    let icon_sz = if btn.ui_icon.is_some() && !btn.label.is_empty() {
        16.0_f32.min(btn.rect.w).min(btn.rect.h)
    } else {
        0.0
    };
    let icon_gap = if icon_sz > 0.0 { 6.0 } else { 0.0 };
    let content_w = icon_sz + icon_gap + label_w;
    let mut text_x = if left_aligned {
        btn.rect.x + 8.0
    } else {
        btn.rect.x + ((btn.rect.w - content_w) * 0.5).max(8.0)
    };
    if let Some(ui_icon) = btn.ui_icon {
        let alpha = if btn.enabled { 1.0 } else { 0.5 };
        if btn.label.is_empty() {
            let sz = (btn.rect.w.min(btn.rect.h) - 6.0).clamp(12.0, 18.0);
            icons.push(IconInstance {
                x: btn.rect.x + (btn.rect.w - sz) * 0.5,
                y: btn.rect.y + (btn.rect.h - sz) * 0.5,
                w: sz,
                h: sz,
                icon_index: ui_icon.index(),
                alpha,
                atlas: IconAtlasKind::Ui,
            });
            return;
        }
        icons.push(IconInstance {
            x: text_x,
            y: btn.rect.y + (btn.rect.h - icon_sz) * 0.5,
            w: icon_sz,
            h: icon_sz,
            icon_index: ui_icon.index(),
            alpha,
            atlas: IconAtlasKind::Ui,
        });
        text_x += icon_sz + icon_gap;
    }

    let fg = if !btn.enabled {
        palette.fg_muted.to_f32_rgba(0.65)
    } else if btn.danger {
        palette.danger.to_f32_rgba(1.0)
    } else {
        palette.fg.to_f32_rgba(1.0)
    };
    emit_ui_text(
        &btn.label,
        text_x,
        center_ui_text_y(btn.rect, ui.cell_h, label_scale),
        (btn.rect.right() - text_x - 6.0).max(0.0),
        fg,
        btn.active,
        label_scale,
        ui,
        ui_texts,
    );
}

fn emit_modal_text_field(
    tf: &ModalTextFieldVisual,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    ui_texts: &mut Vec<UiTextRun>,
    icons: &mut Vec<IconInstance>,
) -> RectF {
    let caret = emit_text_field(
        tf.rect,
        &tf.field,
        tf.focused,
        palette,
        ui,
        quads,
        ui_texts,
    );
    if let Some(rev) = &tf.reveal_button {
        emit_modal_button(rev, palette, ui, quads, ui_texts, icons);
    }
    caret
}

fn emit_text_field(
    rect: RectF,
    field: &TextFieldState,
    focused: bool,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    ui_texts: &mut Vec<UiTextRun>,
) -> RectF {
    let border_color = if field.error.is_some() {
        palette.danger.to_f32_rgba(0.95)
    } else if focused {
        palette.accent.to_f32_rgba(0.95)
    } else {
        palette.border.to_f32_rgba(0.75)
    };
    quads.push(QuadInstance {
        x: rect.x - 1.0,
        y: rect.y - 1.0,
        w: rect.w + 2.0,
        h: rect.h + 2.0,
        color: border_color,
        radius: 5.5,
    });
    quads.push(QuadInstance {
        x: rect.x,
        y: rect.y,
        w: rect.w,
        h: rect.h,
        color: palette.tab_active_bg.to_f32_rgba(1.0),
        radius: 4.5,
    });

    let pad_x = 6.0_f32;
    let inner_x = rect.x + pad_x;
    let inner_w = (rect.w - pad_x * 2.0).max(0.0);
    let logical_scale = 0.88_f32;
    let char_adv = ui.cell_w * logical_scale;
    let text_y = center_ui_text_y(rect, ui.cell_h, logical_scale);
    let measure_prefix = |s: &str, count: usize| -> f32 {
        ui.font_metrics.measure_prefix(s, count, false, logical_scale)
    };
    let scroll_x = field.effective_scroll_x_with(inner_w, char_adv, measure_prefix);

    let (display, pre_start, pre_end) = field.display_with_preedit();

    // Selection highlight background
    if focused
        && !field.has_preedit()
        && let Some((sel_s, sel_e)) = field.selection_range()
    {
        let sx = inner_x + measure_prefix(&display, sel_s) - scroll_x;
        let ex = inner_x + measure_prefix(&display, sel_e) - scroll_x;
        let left = sx.max(inner_x);
        let right = ex.min(inner_x + inner_w);
        if right > left {
            quads.push(QuadInstance {
                x: left,
                y: rect.y + 3.0,
                w: right - left,
                h: (rect.h - 6.0).max(0.0),
                color: palette.accent.to_f32_rgba(0.32),
                radius: 2.0,
            });
        }
    }

    if display.is_empty() && !field.placeholder.is_empty() {
        emit_scrolled_ui_text(
            &field.placeholder,
            inner_x,
            text_y,
            inner_w,
            0.0,
            palette.fg_muted.to_f32_rgba(0.65),
            false,
            logical_scale,
            ui,
            ui_texts,
        );
    } else if !display.is_empty() {
        emit_scrolled_ui_text(
            &display,
            inner_x,
            text_y,
            inner_w,
            scroll_x,
            palette.fg.to_f32_rgba(1.0),
            false,
            logical_scale,
            ui,
            ui_texts,
        );
    }

    // Active IME preedit underline
    if pre_end > pre_start {
        let px0 = (inner_x + measure_prefix(&display, pre_start) - scroll_x).max(inner_x);
        let px1 = (inner_x + measure_prefix(&display, pre_end) - scroll_x).min(inner_x + inner_w);
        if px1 > px0 {
            quads.push(QuadInstance {
                x: px0,
                y: (rect.bottom() - 4.0).max(rect.y),
                w: px1 - px0,
                h: 1.5,
                color: palette.accent.to_f32_rgba(0.95),
                radius: 0.0,
            });
        }
    }

    let caret_char = if pre_end > pre_start {
        pre_end
    } else {
        field.cursor.min(field.char_len())
    };
    let caret_x = (inner_x + measure_prefix(&display, caret_char) - scroll_x)
        .clamp(inner_x, (inner_x + inner_w).max(inner_x));
    let caret_rect = RectF::new(caret_x, rect.y + 3.0, 1.5, (rect.h - 6.0).max(10.0));
    if focused {
        quads.push(QuadInstance {
            x: caret_rect.x,
            y: caret_rect.y,
            w: caret_rect.w,
            h: caret_rect.h,
            color: palette.accent.to_f32_rgba(1.0),
            radius: 0.5,
        });
    }
    caret_rect
}

fn emit_swatch_card(
    sw: &ModalSwatchCardVisual,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    ui_texts: &mut Vec<UiTextRun>,
) {
    let border = if sw.selected {
        palette.accent.to_f32_rgba(1.0)
    } else if sw.hovered {
        palette.border.to_f32_rgba(0.9)
    } else {
        palette.border.to_f32_rgba(0.45)
    };
    quads.push(QuadInstance {
        x: sw.rect.x - 1.0,
        y: sw.rect.y - 1.0,
        w: sw.rect.w + 2.0,
        h: sw.rect.h + 2.0,
        color: border,
        radius: 7.0,
    });
    quads.push(QuadInstance {
        x: sw.rect.x,
        y: sw.rect.y,
        w: sw.rect.w,
        h: sw.rect.h,
        color: sw.swatch.bg.to_f32_rgba(1.0),
        radius: 6.0,
    });

    emit_ui_text(
        &sw.swatch.name,
        sw.rect.x + 8.0,
        sw.rect.y + 6.0,
        (sw.rect.w - 16.0).max(0.0),
        sw.swatch.fg.to_f32_rgba(1.0),
        sw.selected,
        0.86,
        ui,
        ui_texts,
    );

    // 8 ANSI swatch color dots
    let dot_sz = 10.0_f32;
    let dot_gap = 4.0_f32;
    let dot_y = sw.rect.bottom() - dot_sz - 8.0;
    for (i, c) in sw.swatch.ansi_8.iter().enumerate() {
        let dx = sw.rect.x + 8.0 + (i as f32) * (dot_sz + dot_gap);
        if dx + dot_sz > sw.rect.right() - 6.0 {
            break;
        }
        quads.push(QuadInstance {
            x: dx,
            y: dot_y,
            w: dot_sz,
            h: dot_sz,
            color: c.to_f32_rgba(1.0),
            radius: 3.0,
        });
    }
}

fn emit_font_row(
    fr: &ModalFontRowVisual,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    ui_texts: &mut Vec<UiTextRun>,
) {
    let bg = if fr.selected {
        palette.accent.to_f32_rgba(0.28)
    } else if fr.hovered {
        palette.tab_hover_bg.to_f32_rgba(0.6)
    } else {
        palette.bar_bg.to_f32_rgba(0.55)
    };
    quads.push(QuadInstance {
        x: fr.rect.x,
        y: fr.rect.y,
        w: fr.rect.w,
        h: fr.rect.h,
        color: bg,
        radius: 5.0,
    });
    emit_ui_text(
        &fr.font_name,
        fr.rect.x + 8.0,
        center_ui_text_y(fr.rect, ui.cell_h, 0.88),
        (fr.rect.w - 16.0).max(0.0),
        palette.fg.to_f32_rgba(1.0),
        fr.selected,
        0.88,
        ui,
        ui_texts,
    );
}

fn emit_topbar_atlas_button(
    btn: &ChromeButton,
    palette: &ChromePalette,
    radius: f32,
    icon_dim: f32,
    overlay_quads: &mut Vec<QuadInstance>,
    overlay_icons: &mut Vec<IconInstance>,
) {
    // Ghost icon button: highlight only when active or hovered.
    let bg = if btn.active {
        Some(palette.accent.to_f32_rgba(0.25))
    } else if btn.hovered {
        Some(palette.tab_hover_bg.to_f32_rgba(0.45))
    } else {
        None
    };
    if let Some(color) = bg {
        overlay_quads.push(QuadInstance {
            x: btn.rect.x,
            y: btn.rect.y,
            w: btn.rect.w,
            h: btn.rect.h,
            color,
            radius,
        });
    }

    if let Some(idx) = btn.icon_index {
        let sz = icon_dim.min(btn.rect.w).min(btn.rect.h);
        overlay_icons.push(IconInstance {
            x: btn.rect.x + (btn.rect.w - sz) * 0.5,
            y: btn.rect.y + (btn.rect.h - sz) * 0.5,
            w: sz,
            h: sz,
            icon_index: idx,
            alpha: if btn.enabled { 1.0 } else { 0.5 },
            atlas: btn.icon_atlas,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_button(
    btn: &ChromeButton,
    palette: &ChromePalette,
    radius: f32,
    ui: &UiRenderMetrics,
    overlay_quads: &mut Vec<QuadInstance>,
    overlay_ui_texts: &mut Vec<UiTextRun>,
    overlay_icons: &mut Vec<IconInstance>,
) {
    let bg = if !btn.enabled {
        palette.tab_hover_bg.to_f32_rgba(0.22)
    } else if btn.danger {
        palette.danger.to_f32_rgba(0.22)
    } else if btn.active {
        palette.accent.to_f32_rgba(0.25)
    } else if btn.hovered {
        palette.tab_hover_bg.to_f32_rgba(0.65)
    } else {
        palette.tab_hover_bg.to_f32_rgba(0.5)
    };
    overlay_quads.push(QuadInstance {
        x: btn.rect.x,
        y: btn.rect.y,
        w: btn.rect.w,
        h: btn.rect.h,
        color: bg,
        radius,
    });

    let mut text_x = btn.rect.x + 8.0;
    if let Some(idx) = btn.icon_index {
        let alpha = if btn.enabled { 1.0 } else { 0.5 };
        if btn.label.is_empty() {
            let sz = (btn.rect.w.min(btn.rect.h) - 6.0).clamp(14.0, 22.0);
            overlay_icons.push(IconInstance {
                x: btn.rect.x + (btn.rect.w - sz) * 0.5,
                y: btn.rect.y + (btn.rect.h - sz) * 0.5,
                w: sz,
                h: sz,
                icon_index: idx,
                alpha,
                atlas: btn.icon_atlas,
            });
            return;
        }
        let sz = 16.0_f32.min(btn.rect.w).min(btn.rect.h);
        overlay_icons.push(IconInstance {
            x: text_x,
            y: btn.rect.y + (btn.rect.h - sz) * 0.5,
            w: sz,
            h: sz,
            icon_index: idx,
            alpha,
            atlas: btn.icon_atlas,
        });
        text_x += sz + 6.0;
    }

    if let Some(dot) = btn.color_dot {
        overlay_quads.push(QuadInstance {
            x: text_x,
            y: btn.rect.y + (btn.rect.h - 8.0) * 0.5,
            w: 8.0,
            h: 8.0,
            color: dot.to_f32_rgba(1.0),
            radius: 4.0,
        });
        text_x += 12.0;
    }

    let fg = if !btn.enabled {
        palette.fg_muted.to_f32_rgba(0.65)
    } else if btn.danger {
        palette.danger.to_f32_rgba(1.0)
    } else {
        palette.fg.to_f32_rgba(1.0)
    };
    emit_ui_text(
        &btn.label,
        text_x,
        center_ui_text_y(btn.rect, ui.cell_h, 0.9),
        (btn.rect.right() - text_x - 6.0).max(0.0),
        fg,
        btn.active,
        0.9,
        ui,
        overlay_ui_texts,
    );
}

fn emit_caption_button(
    btn: &ChromeButton,
    palette: &ChromePalette,
    ui: &UiRenderMetrics,
    overlay_quads: &mut Vec<QuadInstance>,
    overlay_ui_texts: &mut Vec<UiTextRun>,
) {
    overlay_quads.push(QuadInstance {
        x: btn.rect.x,
        y: btn.rect.y,
        w: btn.rect.w,
        h: btn.rect.h,
        color: palette.bar_bg.to_f32_rgba(1.0),
        radius: 0.0,
    });
    let fg = if btn.danger {
        palette.fg.to_f32_rgba(0.95)
    } else {
        palette.fg_muted.to_f32_rgba(0.95)
    };
    let cap_scale = (0.95_f32).min((btn.rect.h / ui.cell_h.max(1.0)) * 0.75);
    let glyph_w = ui.font_metrics.measure_text(&btn.label, false, cap_scale);
    emit_ui_text_no_ellipsis(
        &btn.label,
        btn.rect.x + ((btn.rect.w - glyph_w) * 0.5).max(4.0),
        center_ui_text_y(btn.rect, ui.cell_h, cap_scale),
        btn.rect.w,
        fg,
        false,
        cap_scale,
        ui,
        overlay_ui_texts,
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_ui_text(
    text: &str,
    x: f32,
    y: f32,
    max_w: f32,
    color: [f32; 4],
    bold: bool,
    logical_scale: f32,
    ui: &UiRenderMetrics,
    out: &mut Vec<UiTextRun>,
) {
    if max_w <= 2.0 || text.is_empty() {
        return;
    }
    out.push(UiTextRun {
        text: text.to_string(),
        x,
        y,
        max_w,
        scroll_x: 0.0,
        color,
        bold,
        scale: logical_scale,
        line_h: ui.cell_h * logical_scale,
        ellipsis: true,
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_ui_text_no_ellipsis(
    text: &str,
    x: f32,
    y: f32,
    max_w: f32,
    color: [f32; 4],
    bold: bool,
    logical_scale: f32,
    ui: &UiRenderMetrics,
    out: &mut Vec<UiTextRun>,
) {
    if max_w <= 2.0 || text.is_empty() {
        return;
    }
    out.push(UiTextRun {
        text: text.to_string(),
        x,
        y,
        max_w,
        scroll_x: 0.0,
        color,
        bold,
        scale: logical_scale,
        line_h: ui.cell_h * logical_scale,
        ellipsis: false,
    });
}

/// Emits sample code lines for the Terminal FontBrowser live-preview panel through the
/// terminal monospace font atlas (`use_ui_font = false`) so `SetFontPreview` updates it live.
#[allow(clippy::too_many_arguments)]
fn emit_terminal_preview_text(
    text: &str,
    x: f32,
    y: f32,
    max_w: f32,
    color: [f32; 4],
    bold: bool,
    logical_scale: f32,
    term_ui_scale: f32,
    out: &mut Vec<GlyphRequest>,
) {
    if max_w <= 2.0 || text.is_empty() {
        return;
    }
    let advance = 7.5 * logical_scale;
    let glyph_scale = logical_scale * term_ui_scale;
    let mut cx = x;
    let limit = x + max_w;
    for ch in text.chars() {
        let span = if is_wide_ui_char(ch) { 2u8 } else { 1u8 };
        let w = advance * f32::from(span);
        if cx + w > limit {
            break;
        }
        if ch != ' ' {
            let mut g = SmallVec::new();
            g.push(ch);
            out.push(GlyphRequest::text(
                cx,
                y,
                g,
                span,
                color,
                bold,
                false,
                glyph_scale,
            ));
        }
        cx += w;
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_scrolled_ui_text(
    text: &str,
    x: f32,
    y: f32,
    max_w: f32,
    scroll_x: f32,
    color: [f32; 4],
    bold: bool,
    logical_scale: f32,
    ui: &UiRenderMetrics,
    out: &mut Vec<UiTextRun>,
) {
    if max_w <= 2.0 || text.is_empty() {
        return;
    }
    out.push(UiTextRun {
        text: text.to_string(),
        x,
        y,
        max_w,
        scroll_x,
        color,
        bold,
        scale: logical_scale,
        line_h: ui.cell_h * logical_scale,
        ellipsis: false,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::{ChromeLayout, ChromeViewState, PlatformChrome};
    use crate::content_processor::CellSpan;
    use dorat_core::theme::{derive_chrome_palette, resolve_theme_spec};
    use dorat_vt::{CellFlags, CursorRenderState, RenderCell, RenderDirty, RenderRow, Rgb as VtRgb};

    fn make_row(y: u16, ch: char, fg: VtRgb, bg: Option<VtRgb>) -> RenderRow {
        RenderRow {
            y,
            dirty: true,
            cells: vec![RenderCell {
                grapheme: SmallVec::from_slice(&[ch]),
                cell_span: 1,
                fg,
                bg,
                underline_color: None,
                flags: CellFlags::default(),
            }],
        }
    }

    fn base_cursor(style: CursorStyle, visible: bool) -> CursorRenderState {
        CursorRenderState {
            visible,
            viewport_visible: visible,
            col: 0,
            row: 0,
            wide_tail: false,
            style,
            blinking: true,
            password_input: false,
        }
    }

    #[test]
    fn cursor_alpha_and_step_ms_match_spec() {
        assert_eq!(cursor_alpha_at(CursorBlinkMode::Off, PowerTier::Full, 0), 1.0);
        assert_eq!(cursor_alpha_at(CursorBlinkMode::Off, PowerTier::Saver, 600), 1.0);

        assert_eq!(cursor_alpha_at(CursorBlinkMode::Blink, PowerTier::Full, 0), 1.0);
        assert_eq!(cursor_alpha_at(CursorBlinkMode::Blink, PowerTier::Full, 599), 1.0);
        assert_eq!(cursor_alpha_at(CursorBlinkMode::Blink, PowerTier::Full, 600), 0.0);
        assert_eq!(cursor_alpha_at(CursorBlinkMode::Blink, PowerTier::Full, 1200), 1.0);

        assert!((cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Full, 0) - 1.0).abs() < 1e-5);
        assert!(
            (cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Full, 800)
                - CURSOR_BREATHING_MIN_ALPHA)
                .abs()
                < 1e-5
        );
        assert!(
            (cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Full, 1600) - 1.0).abs() < 1e-5
        );
        assert!(
            (cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Reduced, 800)
                - CURSOR_BREATHING_MIN_ALPHA)
                .abs()
                < 1e-5
        );

        // PowerTier::Saver downgrades Breathing to classic 600ms Blink (1.0 / 0.0).
        assert_eq!(
            cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Saver, 0),
            1.0
        );
        assert_eq!(
            cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Saver, 600),
            0.0
        );
        assert_eq!(
            cursor_alpha_at(CursorBlinkMode::Breathing, PowerTier::Saver, 1200),
            1.0
        );

        assert_eq!(effective_cursor_step_ms(CursorBlinkMode::Off, PowerTier::Full), None);
        assert_eq!(
            effective_cursor_step_ms(CursorBlinkMode::Blink, PowerTier::Full),
            Some(CURSOR_BLINK_HALF_PERIOD_MS)
        );
        assert_eq!(
            effective_cursor_step_ms(CursorBlinkMode::Breathing, PowerTier::Full),
            Some(33)
        );
        assert_eq!(
            effective_cursor_step_ms(CursorBlinkMode::Breathing, PowerTier::Reduced),
            Some(50)
        );
        assert_eq!(
            effective_cursor_step_ms(CursorBlinkMode::Breathing, PowerTier::Saver),
            Some(CURSOR_BLINK_HALF_PERIOD_MS)
        );
    }

    #[test]
    fn tab_status_anim_scaled_doubles_step_and_guards_zero() {
        let working = TabStatusIcon::Agent(TabAgentStatus::Working);
        let idle = TabStatusIcon::Agent(TabAgentStatus::Idle);
        assert_eq!(tab_status_anim_step_ms(working), Some(125));
        assert_eq!(tab_status_anim_step_ms_scaled(working, 2), Some(250));
        assert_eq!(tab_status_anim_step_ms_scaled(working, 0), Some(125));
        assert_eq!(tab_status_anim_step_ms_scaled(idle, 2), Some(500));
        assert_eq!(tab_status_anim_step_ms_scaled(TabStatusIcon::ShellPrompt, 2), None);

        // At 125ms, scale=1 advances to frame 1 while scale=2 stays on frame 0.
        assert_ne!(
            tab_status_anim_frame_at_elapsed_scaled(working, 125, 1),
            tab_status_anim_frame_at_elapsed_scaled(working, 125, 2)
        );
        assert_eq!(
            tab_status_anim_frame_at_elapsed_scaled(working, 250, 2),
            tab_status_anim_frame_at_elapsed_scaled(working, 125, 1)
        );
    }

    #[test]
    fn snapped_grid_hit_test_accounts_for_scroll_offset_and_clamps_overscan() {
        let mut grid = SnappedGrid {
            origin_x_px: 10.0,
            origin_y_px: 40.0,
            cell_w_px: 10.0,
            cell_h_px: 20.0,
            scale: 1.0,
            scroll_offset_px: 8.0,
        };
        // Outside viewport bounds always returns None.
        assert_eq!(grid.hit_test_cell_px(15.0, 39.9, 4, 5), None);
        assert_eq!(grid.hit_test_cell_px(15.0, 140.0, 4, 5), None);
        // Inside overscan_above strip [40, 48) clamps to row 0.
        assert_eq!(grid.hit_test_cell_px(15.0, 44.0, 4, 5), Some((0, 0)));
        // Row 0 spans [48, 68), row 1 starts at 68.
        assert_eq!(grid.hit_test_cell_px(15.0, 67.9, 4, 5), Some((0, 0)));
        assert_eq!(grid.hit_test_cell_px(15.0, 68.0, 4, 5), Some((0, 1)));

        // Negative scroll shifts content up: row 0 spans [32, 52), overscan_below [132, 140).
        grid.scroll_offset_px = -8.0;
        assert_eq!(grid.hit_test_cell_px(15.0, 51.9, 4, 5), Some((0, 0)));
        assert_eq!(grid.hit_test_cell_px(15.0, 52.0, 4, 5), Some((0, 1)));
        assert_eq!(grid.hit_test_cell_px(15.0, 136.0, 4, 5), Some((0, 4)));
    }

    #[test]
    fn smooth_scroll_emits_overscan_clip_rect_and_terminal_overlays() {
        let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
        let palette = derive_chrome_palette(&theme);
        let fg = VtRgb::new(220, 220, 220);
        let bg = VtRgb::new(20, 20, 28);
        let frame = RenderFrame {
            cols: 1,
            rows: 2,
            dirty: RenderDirty::Full,
            cursor: base_cursor(CursorStyle::Bar, true),
            default_fg: fg,
            default_bg: bg,
            cursor_color: Some(VtRgb::new(0, 220, 120)),
            rows_data: vec![
                make_row(0, 'A', fg, Some(VtRgb::new(40, 40, 50))),
                make_row(1, 'B', fg, Some(VtRgb::new(50, 50, 60))),
            ],
            overscan_above: Some(make_row(0, 'T', fg, Some(VtRgb::new(30, 30, 40)))),
            overscan_below: Some(make_row(2, 'Z', fg, Some(VtRgb::new(60, 60, 70)))),
        };
        let mut chrome = ChromeLayout::compute(
            PlatformChrome::MacOs,
            800.0,
            600.0,
            &ChromeViewState::default(),
        );
        chrome.hovered_url_spans = vec![CellSpan {
            row: 0,
            col_start: 0,
            col_end: 1,
        }];

        // Positive scroll (+8px): overscan_above rendered at virtual row -1, terminal_clip_rect set.
        let scene_pos = build_scene_with_opts(
            Some(&frame),
            chrome.clone(),
            &theme,
            &palette,
            10.0,
            20.0,
            1.0,
            true,
            None,
            0,
            SceneRenderOpts {
                scroll_offset_px: 8.0,
                ..SceneRenderOpts::default()
            },
        );
        assert_eq!(scene_pos.terminal_clip_rect, Some(chrome.terminal_viewport));
        assert_eq!(scene_pos.terminal_snapped_grid.scroll_offset_px, 8.0);
        let chars_pos: Vec<char> = scene_pos.glyphs.iter().map(|g| g.grapheme[0]).collect();
        assert_eq!(chars_pos, vec!['T', 'A', 'B']);
        // Seam check: overscan_above bottom == row 0 top.
        assert!((scene_pos.bg_quads[0].y + scene_pos.bg_quads[0].h - scene_pos.bg_quads[1].y).abs() < 1e-4);
        // Non-block Bar cursor + URL underline both reside in `terminal_overlay_quads`.
        assert_eq!(scene_pos.terminal_overlay_quads.len(), 2);

        // Negative scroll (-8px): overscan_below rendered at virtual row `rows` (2).
        let scene_neg = build_scene_with_opts(
            Some(&frame),
            chrome.clone(),
            &theme,
            &palette,
            10.0,
            20.0,
            1.0,
            true,
            None,
            0,
            SceneRenderOpts {
                scroll_offset_px: -8.0,
                ..SceneRenderOpts::default()
            },
        );
        assert_eq!(scene_neg.terminal_clip_rect, Some(chrome.terminal_viewport));
        let chars_neg: Vec<char> = scene_neg.glyphs.iter().map(|g| g.grapheme[0]).collect();
        assert_eq!(chars_neg, vec!['A', 'B', 'Z']);
        assert!((scene_neg.bg_quads[1].y + scene_neg.bg_quads[1].h - scene_neg.bg_quads[2].y).abs() < 1e-4);

        // Zero scroll: no scissor clip and no overscan rows emitted.
        let scene_zero = build_scene_with_opts(
            Some(&frame),
            chrome,
            &theme,
            &palette,
            10.0,
            20.0,
            1.0,
            true,
            None,
            0,
            SceneRenderOpts::default(),
        );
        assert_eq!(scene_zero.terminal_clip_rect, None);
        let chars_zero: Vec<char> = scene_zero.glyphs.iter().map(|g| g.grapheme[0]).collect();
        assert_eq!(chars_zero, vec!['A', 'B']);
    }

    #[test]
    fn block_cursor_alpha_breathing_hide_and_unfocused_hollow() {
        let mut theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
        theme.cursor_color = Some(Rgb::new(200, 200, 200));
        theme.cursor_text = Some(Rgb::new(190, 190, 190));
        let palette = derive_chrome_palette(&theme);
        let fg = VtRgb::new(220, 220, 220);
        let bg = VtRgb::new(20, 20, 20);
        let frame = RenderFrame {
            cols: 1,
            rows: 1,
            dirty: RenderDirty::Full,
            cursor: base_cursor(CursorStyle::Block, true),
            default_fg: fg,
            default_bg: bg,
            cursor_color: None,
            rows_data: vec![make_row(0, 'X', fg, None)],
            overscan_above: None,
            overscan_below: None,
        };
        let chrome = ChromeLayout::compute(
            PlatformChrome::MacOs,
            800.0,
            600.0,
            &ChromeViewState::default(),
        );

        // 1. Alpha 0.0 (Blink off-phase): hides block cursor completely and emits no hollow overlay.
        let hidden = build_scene_with_opts(
            Some(&frame),
            chrome.clone(),
            &theme,
            &palette,
            10.0,
            20.0,
            1.0,
            true,
            None,
            0,
            SceneRenderOpts {
                cursor_alpha: 0.0,
                minimum_contrast: 3.0,
                ..SceneRenderOpts::default()
            },
        );
        assert!(hidden.bg_quads.is_empty());
        assert!(hidden.terminal_overlay_quads.is_empty());

        // 2. Breathing alpha 0.5: interpolates background toward cursor_rgb and enforces contrast.
        let mid = build_scene_with_opts(
            Some(&frame),
            chrome.clone(),
            &theme,
            &palette,
            10.0,
            20.0,
            1.0,
            true,
            None,
            0,
            SceneRenderOpts {
                cursor_alpha: 0.5,
                minimum_contrast: 4.5,
                ..SceneRenderOpts::default()
            },
        );
        assert_eq!(mid.bg_quads.len(), 1);
        let expected_bg = lerp_rgb(Rgb::new(20, 20, 20), Rgb::new(200, 200, 200), 0.5);
        assert_eq!(mid.bg_quads[0].color, expected_bg.to_f32_rgba(1.0));
        assert!(mid.terminal_overlay_quads.is_empty());
        // Low-contrast cursor_text (190,190,190) against mid-gray (110,110,110) must be adjusted.
        assert_ne!(mid.glyphs[0].color, Rgb::new(190, 190, 190).to_f32_rgba(1.0));

        // 3. Unfocused window ignores cursor_alpha and draws static 4-edge BlockHollow at alpha 1.0.
        let unfocused = build_scene_with_opts(
            Some(&frame),
            chrome,
            &theme,
            &palette,
            10.0,
            20.0,
            1.0,
            false,
            None,
            0,
            SceneRenderOpts {
                cursor_alpha: 0.0,
                ..SceneRenderOpts::default()
            },
        );
        assert!(unfocused.bg_quads.is_empty());
        assert_eq!(unfocused.terminal_overlay_quads.len(), 4);
        assert!(
            unfocused
                .terminal_overlay_quads
                .iter()
                .all(|q| (q.color[3] - 1.0).abs() < 1e-6)
        );
    }

    #[test]
    fn ui_font_metrics_and_tab_text_emit_native_ui_text_runs_without_fake_multipliers() {
        let mono = UiFontMetrics::fallback(7.8, 17.0);
        assert!(mono.is_monospace);
        assert!(
            (mono.char_advance('M', false, 0.9) - mono.char_advance('u', false, 0.9)).abs() < 1e-5,
            "monospace UI metrics must give identical advance to 'M' and 'u'"
        );
        assert!(
            (mono.char_advance('l', false, 0.9) - mono.char_advance('u', false, 0.9)).abs() < 1e-5,
            "monospace UI metrics must not shrink 'l' below 'u'"
        );
        assert!(
            (mono.measure_text("Mudsl", false, 0.9) - 5.0 * 7.8 * 0.9).abs() < 1e-4,
            "monospace string width must equal len * cell_w * scale"
        );

        let mut prop = UiFontMetrics::fallback(7.5, 16.0);
        prop.is_monospace = false;
        prop.ascii_regular[(b'M' - 0x20) as usize] = 10.6;
        prop.ascii_regular[(b'u' - 0x20) as usize] = 7.2;
        prop.ascii_regular[(b'l' - 0x20) as usize] = 2.9;
        assert_ne!(
            mono.metrics_hash(),
            prop.metrics_hash(),
            "metrics_hash must distinguish proportional vs monospace advance tables"
        );
        assert!(
            prop.char_advance('M', false, 1.0) > prop.char_advance('u', false, 1.0)
                && prop.char_advance('u', false, 1.0) > prop.char_advance('l', false, 1.0)
        );

        let theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
        let palette = derive_chrome_palette(&theme);
        let state = ChromeViewState {
            tabs: vec![dorat_core::workspace::TabMeta {
                id: "t1".to_string(),
                workspace_id: "ws1".to_string(),
                title: "Mudsl".to_string(),
                initial_title: None,
                custom_title: None,
                cwd: None,
                shell: None,
                exit_state: dorat_core::workspace::TabExitState::Running,
                attention: false,
                agent_status: dorat_core::workspace::TabAgentStatus::None,
                runtime_status: dorat_core::workspace::PaneRuntimeStatus::default(),
                cols: 80,
                rows: 25,
            }],
            active_tab_id: Some("t1".to_string()),
            ..ChromeViewState::default()
        };
        let chrome = ChromeLayout::compute(PlatformChrome::MacOs, 900.0, 600.0, &state);
        let scene = build_scene_with_opts(
            None,
            chrome,
            &theme,
            &palette,
            8.0,
            16.0,
            1.0,
            true,
            None,
            0,
            SceneRenderOpts {
                ui_font_metrics: Some(Arc::new(mono)),
                ..SceneRenderOpts::default()
            },
        );
        let tab_run = scene
            .overlay_ui_texts
            .iter()
            .find(|r| r.text == "Mudsl")
            .expect("tab title 'Mudsl' must be emitted as a single native UiTextRun");
        assert!(tab_run.ellipsis);
        assert!(tab_run.bold);
        assert_eq!(tab_run.scroll_x, 0.0);
        assert!(
            !scene.overlay_glyphs.iter().any(|g| g.use_ui_font),
            "tab titles must not be split into per-char GlyphRequest::ui_text"
        );
    }
}
