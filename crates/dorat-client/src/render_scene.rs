//! Shared GPU scene builder turning `dorat_vt::RenderFrame` + `ChromeLayout` into
//! platform-independent quad, glyph, icon, and hardware-scissored `OverlayLayer`
//! primitives consumed by macOS Metal and Windows D3D11.

use dorat_core::config::{DEFAULT_MINIMUM_CONTRAST, DEFAULT_UI_FONT_SIZE};
use dorat_core::grid::{MIN_COLS, MIN_ROWS, ViewportTransform};
use dorat_core::icons::{STATUS_FRAMES_PER_STATE, UiIconId, status_icon_frame_index};
use dorat_core::theme::{
    ChromePalette, GhosttyTheme, SelectionColor, ensure_minimum_contrast, is_nerd_font_symbol,
    no_min_contrast_char,
};
use dorat_core::workspace::TabAgentStatus;
use dorat_core::Rgb;
use dorat_vt::{CursorStyle, RenderFrame, UnderlineStyle};
use smallvec::SmallVec;

use crate::box_drawing::{box_drawing_rects, is_procedural_mask_glyph};
use crate::chrome::{ChromeButton, ChromeLayout, RectF, UiMetrics};
use crate::modals::{
    ContextMenuLayout, ModalButtonVisual, ModalFontRowVisual, ModalIconTileVisual,
    ModalLabelVisual, ModalLayout, ModalProgressBarVisual, ModalSectionCard, ModalSwatchCardVisual,
    ModalTextFieldVisual,
};
use crate::text_field::{TextFieldState, is_wide_ui_char, measure_prefix_width};

/// Animation frame step (ms) for fast status states (`Working | Done | Error | Blocked`, 8 FPS).
pub const STATUS_ANIM_FAST_STEP_MS: u64 = 125;

/// Animation frame step (ms) for `Idle` status state (`zzz` thought bubble, 4 FPS).
pub const STATUS_ANIM_IDLE_STEP_MS: u64 = 250;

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

/// Gentle proportional width multiplier for non-editable UI text so proportional UI fonts
/// (such as SF Pro / Segoe UI) never overlap wide glyphs (`W`, `M`) or over-space narrow ones.
#[inline]
pub(crate) fn ui_char_width_factor(ch: char) -> f32 {
    if is_wide_ui_char(ch) {
        return 2.0;
    }
    match ch {
        'W' | 'M' | '@' | '%' | '&' => 1.28,
        'm' | 'w' | 'G' | 'O' | 'Q' | 'D' | 'H' | 'N' | 'U' | 'A' | 'B' | 'C' | 'K' | 'R' | 'V'
        | 'X' | 'Y' => 1.12,
        'i' | 'l' | 'I' | '1' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' | '`' | 'j' | 'f'
        | 't' | 'r' => 0.78,
        ' ' => 0.72,
        _ => 1.0,
    }
}

/// Measures non-editable UI string width in logical points using [`ui_char_width_factor`].
#[inline]
pub(crate) fn measure_ui_text_width(text: &str, base_advance: f32) -> f32 {
    let adv = if base_advance.is_finite() && base_advance > 0.0 {
        base_advance
    } else {
        7.5
    };
    text.chars().map(|ch| adv * ui_char_width_factor(ch)).sum()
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
}

impl SnappedGrid {
    /// Converts the snapped physical-pixel grid origin back to logical points.
    #[inline]
    pub fn origin_pt(&self) -> (f32, f32) {
        let s = if self.scale > 0.0 { self.scale } else { 1.0 };
        (self.origin_x_px / s, self.origin_y_px / s)
    }

    /// Maps a client-relative physical-pixel coordinate `(x_px, y_px)` onto a grid cell
    /// `(col, row)`, returning `None` when outside `cols × rows` or when grid metrics are invalid.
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
        let col_f = ((x_px - self.origin_x_px) / self.cell_w_px).floor();
        let row_f = ((y_px - self.origin_y_px) / self.cell_h_px).floor();
        if col_f < 0.0 || row_f < 0.0 || col_f >= f32::from(cols) || row_f >= f32::from(rows) {
            return None;
        }
        Some((col_f as u16, row_f as u16))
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
    }
}

/// Additional rendering options consumed by [`build_scene_with_opts`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneRenderOpts {
    pub backing_scale: f32,
    pub minimum_contrast: f32,
    pub ui_cell_w: f32,
    pub ui_cell_h: f32,
    pub ui_font_size: f32,
}

impl Default for SceneRenderOpts {
    fn default() -> Self {
        Self {
            backing_scale: 1.0,
            minimum_contrast: DEFAULT_MINIMUM_CONTRAST,
            ui_cell_w: 7.5,
            ui_cell_h: 15.5,
            ui_font_size: DEFAULT_UI_FONT_SIZE,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct UiRenderMetrics {
    cell_w: f32,
    cell_h: f32,
    font_size: f32,
    term_ui_scale: f32,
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
    pub icons: Vec<IconInstance>,
}

impl OverlayLayer {
    pub fn is_empty(&self) -> bool {
        self.quads.is_empty() && self.glyphs.is_empty() && self.icons.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SceneFrame {
    pub win_w: f32,
    pub win_h: f32,
    pub clear_color: [f32; 4],
    pub bg_quads: Vec<QuadInstance>,
    pub glyphs: Vec<GlyphRequest>,
    pub overlay_quads: Vec<QuadInstance>,
    pub overlay_glyphs: Vec<GlyphRequest>,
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
    let grid = snap_terminal_grid(vp, &tf, opts.backing_scale);

    let default_bg = render_frame
        .map(|f| vt_to_core_rgb(f.default_bg))
        .unwrap_or(theme.background);
    let default_fg = render_frame
        .map(|f| vt_to_core_rgb(f.default_fg))
        .unwrap_or(theme.foreground);
    let clear_color = default_bg.to_f32_rgba(opacity);

    let mut bg_quads = Vec::with_capacity(256);
    let mut glyphs = Vec::with_capacity(512);
    let mut overlay_quads = Vec::with_capacity(64);
    let mut overlay_glyphs = Vec::with_capacity(128);
    let mut overlay_icons = Vec::with_capacity(16);
    let mut overlay_layers: Vec<OverlayLayer> = Vec::new();
    let mut ime_cursor_rect: Option<RectF> = None;

    let suppress_terminal_preedit = chrome.modal.is_some() || chrome.inline_tab_rename.is_some();
    let effective_terminal_preedit = if suppress_terminal_preedit {
        None
    } else {
        preedit
    };

    if let Some(frame) = render_frame {
        let term_ime = emit_terminal_grid(
            frame,
            vp,
            &tf,
            grid,
            theme,
            default_fg,
            default_bg,
            focused && !suppress_terminal_preedit,
            effective_terminal_preedit,
            opts.minimum_contrast,
            &mut bg_quads,
            &mut glyphs,
            &mut overlay_quads,
            &mut overlay_glyphs,
        );
        ime_cursor_rect = term_ime;
    }

    // URL hover 1px accent underline overlays (suppressed while modal is open).
    if chrome.modal.is_none()
        && !chrome.hovered_url_spans.is_empty()
        && tf.cell_w * tf.scale > 0.0
        && tf.cell_h * tf.scale > 0.0
    {
        let s = grid.scale;
        let ul_h_px = (grid.cell_h_px / 14.0).round().max(1.0);
        let ul_color = palette.accent.to_f32_rgba(0.95);
        for span in &chrome.hovered_url_spans {
            if span.col_end <= span.col_start {
                continue;
            }
            let x0_px = grid.origin_x_px + f32::from(span.col_start) * grid.cell_w_px;
            let y0_px = (grid.origin_y_px
                + (f32::from(span.row) + 1.0) * grid.cell_h_px
                - ul_h_px
                - 1.0)
                .max(grid.origin_y_px);
            let w_px = f32::from(span.col_end - span.col_start) * grid.cell_w_px;
            overlay_quads.push(QuadInstance {
                x: x0_px / s,
                y: y0_px / s,
                w: w_px / s,
                h: ul_h_px / s,
                color: ul_color,
                radius: 0.0,
            });
        }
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
    let ui = UiRenderMetrics {
        cell_w: if opts.ui_cell_w.is_finite() && opts.ui_cell_w > 0.0 {
            opts.ui_cell_w
        } else {
            ui_defaults.char_w
        },
        cell_h: if opts.ui_cell_h.is_finite() && opts.ui_cell_h > 0.0 {
            opts.ui_cell_h
        } else {
            ui_defaults.cell_h
        },
        font_size: ui_defaults.font_size,
        term_ui_scale,
    };

    emit_chrome(
        &chrome,
        palette,
        ui,
        status_anim_elapsed_ms,
        &mut overlay_quads,
        &mut overlay_glyphs,
        &mut overlay_icons,
        &mut overlay_layers,
        &mut ime_cursor_rect,
    );

    if let Some(modal) = &chrome.modal {
        emit_modal(
            modal,
            palette,
            ui,
            chrome.win_w,
            chrome.win_h,
            &mut overlay_layers,
            &mut ime_cursor_rect,
        );
    }

    if let Some(menu) = &chrome.context_menu {
        emit_context_menu(menu, palette, ui, &mut overlay_layers);
    }

    SceneFrame {
        win_w: chrome.win_w,
        win_h: chrome.win_h,
        clear_color,
        bg_quads,
        glyphs,
        overlay_quads,
        overlay_glyphs,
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

struct TerminalRowEmitCtx<'a> {
    row: &'a dorat_vt::RenderRow,
    row_styles: &'a [PreCursorCellStyle],
    grid: SnappedGrid,
    tf_scale: f32,
    default_bg: Rgb,
    cursor_rgb: Rgb,
    cursor_text_rgb: Rgb,
    cursor_row_active: bool,
    solid_block_cursor: bool,
    cursor_head_col: u16,
    cursor_span: u8,
    cursor_end_col: u16,
    minimum_contrast: f32,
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
    let y0_px = ctx.grid.origin_y_px + f32::from(ctx.row.y) * ctx.grid.cell_h_px;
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
            bg_quads.push(QuadInstance {
                x: cx,
                y: cy,
                w: cur_w_px / s,
                h: single_ch,
                color: ctx.cursor_rgb.to_f32_rgba(1.0),
                radius: 0.0,
            });
            let eff_bg = ctx.cursor_rgb;
            eff_fg = ctx.cursor_text_rgb;
            let exempt_min_contrast = cell
                .grapheme
                .first()
                .is_some_and(|&ch| no_min_contrast_char(ch));
            if !exempt_min_contrast {
                eff_fg = ensure_minimum_contrast(eff_fg, eff_bg, ctx.minimum_contrast);
            }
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
fn emit_terminal_grid(
    frame: &RenderFrame,
    vp: RectF,
    tf: &ViewportTransform,
    grid: SnappedGrid,
    theme: &GhosttyTheme,
    default_fg: Rgb,
    default_bg: Rgb,
    focused: bool,
    preedit: Option<&str>,
    minimum_contrast: f32,
    bg_quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
    overlay_quads: &mut Vec<QuadInstance>,
    overlay_glyphs: &mut Vec<GlyphRequest>,
) -> Option<RectF> {
    if tf.cell_w * tf.scale <= 0.0 || tf.cell_h * tf.scale <= 0.0 {
        return None;
    }

    let s = grid.scale;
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
    let solid_block_cursor = show_cursor && focused && cursor.style == CursorStyle::Block;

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

    for row in &frame.rows_data {
        row_styles.clear();
        row_styles.extend(
            row.cells
                .iter()
                .map(|c| compute_pre_cursor_style(c, theme, default_bg, minimum_contrast)),
        );

        let cursor_row_active = show_cursor && cursor.row == row.y;
        let ctx = TerminalRowEmitCtx {
            row,
            row_styles: &row_styles,
            grid,
            tf_scale: tf.scale,
            default_bg,
            cursor_rgb,
            cursor_text_rgb,
            cursor_row_active,
            solid_block_cursor,
            cursor_head_col,
            cursor_span,
            cursor_end_col,
            minimum_contrast,
        };

        let y0_px = grid.origin_y_px + f32::from(row.y) * grid.cell_h_px;
        let cy = y0_px / s;

        let mut col_idx = 0usize;
        while col_idx < row.cells.len() {
            if !is_ligature_candidate(&row.cells[col_idx]) {
                emit_single_terminal_cell(&ctx, col_idx, bg_quads, glyphs);
                col_idx += 1;
                continue;
            }

            let start = col_idx;
            let base_style = row_styles[start];
            let mut end = start + 1;
            while end < row.cells.len()
                && is_ligature_candidate(&row.cells[end])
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
                    scale: tf.scale,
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

    let mut term_ime_rect = if show_cursor {
        Some(RectF::new(
            (grid.origin_x_px + f32::from(cursor_head_col) * grid.cell_w_px) / s,
            (grid.origin_y_px + f32::from(cursor.row) * grid.cell_h_px) / s,
            single_cw,
            single_ch,
        ))
    } else {
        Some(RectF::new(
            grid.origin_x_px / s,
            grid.origin_y_px / s,
            single_cw,
            single_ch,
        ))
    };

    // Non-block or unfocused cursor overlays (Bar / Underline / Hollow Block).
    if show_cursor && !solid_block_cursor {
        let cx_px = grid.origin_x_px + f32::from(cursor_head_col) * grid.cell_w_px;
        let cy_px = grid.origin_y_px + f32::from(cursor.row) * grid.cell_h_px;
        let cur_w_px = grid.cell_w_px * f32::from(cursor_span);
        let cx = cx_px / s;
        let cy = cy_px / s;
        let cur_w = cur_w_px / s;
        let color = cursor_rgb.to_f32_rgba(1.0);
        let stroke_px = (tf.scale * s).round().max(1.0);
        let stroke = stroke_px / s;

        let effective_style = if !focused {
            CursorStyle::BlockHollow
        } else {
            cursor.style
        };

        match effective_style {
            CursorStyle::BlockHollow | CursorStyle::Block => {
                overlay_quads.push(QuadInstance {
                    x: cx,
                    y: cy,
                    w: cur_w,
                    h: stroke,
                    color,
                    radius: 0.0,
                });
                overlay_quads.push(QuadInstance {
                    x: cx,
                    y: (cy_px + (grid.cell_h_px - stroke_px).max(0.0)) / s,
                    w: cur_w,
                    h: stroke,
                    color,
                    radius: 0.0,
                });
                overlay_quads.push(QuadInstance {
                    x: cx,
                    y: cy,
                    w: stroke,
                    h: single_ch,
                    color,
                    radius: 0.0,
                });
                overlay_quads.push(QuadInstance {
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
                overlay_quads.push(QuadInstance {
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
                overlay_quads.push(QuadInstance {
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
        let py_px = grid.origin_y_px + f32::from(base_row) * grid.cell_h_px;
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
    ui: UiRenderMetrics,
    status_anim_elapsed_ms: u64,
    overlay_quads: &mut Vec<QuadInstance>,
    overlay_glyphs: &mut Vec<GlyphRequest>,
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
                &mut layer.glyphs,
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
        if let Some(frame_idx) =
            status_anim_frame_at_elapsed(tab.agent_status, status_anim_elapsed_ms)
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
            overlay_glyphs,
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

    // Full-height workspace name immediately left of `+` (same color as inactive tab text: `palette.fg_muted`).
    if let Some(ws_rect) = chrome.workspace_title_rect
        && !chrome.workspace_title_text.is_empty()
        && ws_rect.w > 2.0
    {
        let target_h = (chrome.topbar_rect.h - 2.0).max(12.0);
        let y = ws_rect.y + ((ws_rect.h - target_h) * 0.5).max(0.0);
        let height_scale = target_h / ui.cell_h.max(1.0);
        let base_adv = ui.cell_w * height_scale;
        let text_w = measure_ui_text_width(&chrome.workspace_title_text, base_adv);
        let start_x = (ws_rect.right() - text_w).max(ws_rect.x);
        let avail_w = (ws_rect.right() - start_x).max(0.0);
        emit_ui_text_with_height(
            &chrome.workspace_title_text,
            start_x,
            y,
            avail_w,
            palette.fg_muted.to_f32_rgba(1.0),
            false,
            base_adv,
            target_h,
            overlay_glyphs,
        );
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
        emit_caption_button(btn, palette, ui, overlay_quads, overlay_glyphs);
    }
    if let Some(btn) = &chrome.caption_max {
        emit_caption_button(btn, palette, ui, overlay_quads, overlay_glyphs);
    }
    if let Some(btn) = &chrome.caption_close {
        emit_caption_button(btn, palette, ui, overlay_quads, overlay_glyphs);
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
            overlay_glyphs,
        );
        emit_button(
            &banner.restart_button,
            palette,
            4.0,
            ui,
            overlay_quads,
            overlay_glyphs,
            overlay_icons,
        );
    }

    // Empty workspace state
    if let Some(empty) = &chrome.empty_state {
        let msg_w = measure_ui_text_width(&empty.message, ui.cell_w * 0.95);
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
            overlay_glyphs,
        );
        emit_button(
            &empty.new_tab_button,
            palette,
            6.0,
            ui,
            overlay_quads,
            overlay_glyphs,
            overlay_icons,
        );
    }

    // Popover panel (Workspace popover or legacy Settings popover)
    if let Some(pop) = &chrome.popover {
        overlay_quads.push(QuadInstance {
            x: pop.rect.x - 1.0,
            y: pop.rect.y - 1.0,
            w: pop.rect.w + 2.0,
            h: pop.rect.h + 2.0,
            color: palette.border.to_f32_rgba(0.85),
            radius: 9.0,
        });
        overlay_quads.push(QuadInstance {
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
            overlay_glyphs,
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
                overlay_glyphs,
            );
            ny += notice_step;
        }
        for item in &pop.items {
            emit_button(
                item,
                palette,
                5.0,
                ui,
                overlay_quads,
                overlay_glyphs,
                overlay_icons,
            );
        }
    }
}

fn emit_modal(
    modal: &ModalLayout,
    palette: &ChromePalette,
    ui: UiRenderMetrics,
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
        &mut base.glyphs,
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
            &mut base.glyphs,
            &mut base.icons,
        );
    }

    for card in &modal.static_cards {
        emit_section_card(card, palette, ui, &mut base.quads, &mut base.glyphs);
    }
    for bar in &modal.static_progress_bars {
        emit_modal_progress_bar(bar, palette, &mut base.quads);
    }
    for lbl in &modal.static_labels {
        emit_modal_label(lbl, palette, ui, &mut base.glyphs);
    }
    for btn in &modal.static_buttons {
        emit_modal_button(
            btn,
            palette,
            ui,
            &mut base.quads,
            &mut base.glyphs,
            &mut base.icons,
        );
    }
    for tf in &modal.static_fields {
        let caret = emit_modal_text_field(
            tf,
            palette,
            ui,
            &mut base.quads,
            &mut base.glyphs,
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
                &mut scroll_layer.glyphs,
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
            emit_modal_label(lbl, palette, ui, &mut scroll_layer.glyphs);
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
                &mut scroll_layer.glyphs,
                &mut scroll_layer.icons,
            );
        }
        for tf in &modal.scroll_fields {
            let caret = emit_modal_text_field(
                tf,
                palette,
                ui,
                &mut scroll_layer.quads,
                &mut scroll_layer.glyphs,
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
                &mut scroll_layer.glyphs,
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
                &mut scroll_layer.glyphs,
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
            &mut preview_layer.glyphs,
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
                    &mut preview_layer.glyphs,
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

fn emit_context_menu(
    menu: &ContextMenuLayout,
    palette: &ChromePalette,
    ui: UiRenderMetrics,
    overlay_layers: &mut Vec<OverlayLayer>,
) {
    if menu.rect.w <= 0.0 || menu.rect.h <= 0.0 {
        return;
    }
    let mut layer = OverlayLayer {
        clip_rect: Some(menu.rect),
        ..OverlayLayer::default()
    };
    layer.quads.push(QuadInstance {
        x: menu.rect.x,
        y: menu.rect.y,
        w: menu.rect.w,
        h: menu.rect.h,
        color: palette.popover_bg.to_f32_rgba(0.99),
        radius: 8.0,
    });
    for item in &menu.items {
        if item.hovered {
            layer.quads.push(QuadInstance {
                x: item.rect.x,
                y: item.rect.y,
                w: item.rect.w,
                h: item.rect.h,
                color: palette.accent.to_f32_rgba(0.28),
                radius: 5.0,
            });
        }
        let icon_sz = 16.0_f32.min(item.rect.h);
        layer.icons.push(IconInstance {
            x: item.rect.x + 8.0,
            y: item.rect.y + (item.rect.h - icon_sz) * 0.5,
            w: icon_sz,
            h: icon_sz,
            icon_index: item.ui_icon.index(),
            alpha: 1.0,
            atlas: IconAtlasKind::Ui,
        });
        emit_ui_text(
            &item.label,
            item.rect.x + 30.0,
            center_ui_text_y(item.rect, ui.cell_h, 0.9),
            (item.rect.w - 36.0).max(0.0),
            palette.fg.to_f32_rgba(1.0),
            item.hovered,
            0.9,
            ui,
            &mut layer.glyphs,
        );
    }
    overlay_layers.push(layer);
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
    ui: UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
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
            glyphs,
        );
    }
}

fn emit_modal_label(
    lbl: &ModalLabelVisual,
    palette: &ChromePalette,
    ui: UiRenderMetrics,
    glyphs: &mut Vec<GlyphRequest>,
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
        glyphs,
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
    ui: UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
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
            emit_ui_text(
                "\u{2713}",
                box_x + 2.5,
                center_ui_text_y(check_rect, ui.cell_h, check_scale),
                box_sz,
                check_fg,
                true,
                check_scale,
                ui,
                glyphs,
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
            glyphs,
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
    let label_w = measure_ui_text_width(&btn.label, ui.cell_w * label_scale);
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
        glyphs,
    );
}

fn emit_modal_text_field(
    tf: &ModalTextFieldVisual,
    palette: &ChromePalette,
    ui: UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
    icons: &mut Vec<IconInstance>,
) -> RectF {
    let caret = emit_text_field(
        tf.rect,
        &tf.field,
        tf.focused,
        palette,
        ui,
        quads,
        glyphs,
    );
    if let Some(rev) = &tf.reveal_button {
        emit_modal_button(rev, palette, ui, quads, glyphs, icons);
    }
    caret
}

fn emit_text_field(
    rect: RectF,
    field: &TextFieldState,
    focused: bool,
    palette: &ChromePalette,
    ui: UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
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
    let scroll_x = field.effective_scroll_x(inner_w, char_adv);

    let (display, pre_start, pre_end) = field.display_with_preedit();

    // Selection highlight background
    if focused
        && !field.has_preedit()
        && let Some((sel_s, sel_e)) = field.selection_range()
    {
        let sx = inner_x + measure_prefix_width(&display, sel_s, char_adv) - scroll_x;
        let ex = inner_x + measure_prefix_width(&display, sel_e, char_adv) - scroll_x;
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
            false,
            glyphs,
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
            false,
            glyphs,
        );
    }

    // Active IME preedit underline
    if pre_end > pre_start {
        let px0 = (inner_x + measure_prefix_width(&display, pre_start, char_adv) - scroll_x)
            .max(inner_x);
        let px1 = (inner_x + measure_prefix_width(&display, pre_end, char_adv) - scroll_x)
            .min(inner_x + inner_w);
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
    let caret_x = (inner_x + measure_prefix_width(&display, caret_char, char_adv) - scroll_x)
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
    ui: UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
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
        glyphs,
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
    ui: UiRenderMetrics,
    quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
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
        glyphs,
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
    ui: UiRenderMetrics,
    overlay_quads: &mut Vec<QuadInstance>,
    overlay_glyphs: &mut Vec<GlyphRequest>,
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
        overlay_glyphs,
    );
}

fn emit_caption_button(
    btn: &ChromeButton,
    palette: &ChromePalette,
    ui: UiRenderMetrics,
    overlay_quads: &mut Vec<QuadInstance>,
    overlay_glyphs: &mut Vec<GlyphRequest>,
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
    let glyph_w = measure_ui_text_width(&btn.label, ui.cell_w * cap_scale);
    emit_ui_text(
        &btn.label,
        btn.rect.x + ((btn.rect.w - glyph_w) * 0.5).max(4.0),
        center_ui_text_y(btn.rect, ui.cell_h, cap_scale),
        btn.rect.w,
        fg,
        false,
        cap_scale,
        ui,
        overlay_glyphs,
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
    ui: UiRenderMetrics,
    out: &mut Vec<GlyphRequest>,
) {
    emit_scrolled_ui_text(text, x, y, max_w, 0.0, color, bold, logical_scale, ui, true, out);
}

#[allow(clippy::too_many_arguments)]
fn emit_ui_text_with_height(
    text: &str,
    x: f32,
    y: f32,
    max_w: f32,
    color: [f32; 4],
    bold: bool,
    base_advance: f32,
    target_height_pt: f32,
    out: &mut Vec<GlyphRequest>,
) {
    if max_w <= 2.0 || text.is_empty() {
        return;
    }
    let advance = base_advance.max(1.0);
    let mut cx = x;
    let limit = x + max_w;
    for ch in text.chars() {
        let span = if is_wide_ui_char(ch) { 2u8 } else { 1u8 };
        let w = advance * ui_char_width_factor(ch);
        if cx + w > limit + 0.5 {
            break;
        }
        if ch != ' ' {
            let mut g = SmallVec::new();
            g.push(ch);
            out.push(GlyphRequest::ui_text(
                cx,
                y,
                g,
                span,
                color,
                bold,
                false,
                1.0,
                Some(target_height_pt),
            ));
        }
        cx += w;
    }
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
    ui: UiRenderMetrics,
    proportional: bool,
    out: &mut Vec<GlyphRequest>,
) {
    if max_w <= 2.0 || text.is_empty() {
        return;
    }
    let advance = ui.cell_w * logical_scale;
    let mut cx = x - scroll_x;
    let limit = x + max_w;
    for ch in text.chars() {
        let span = if is_wide_ui_char(ch) { 2u8 } else { 1u8 };
        let w = if proportional {
            advance * ui_char_width_factor(ch)
        } else {
            advance * f32::from(span)
        };
        if cx + w > limit {
            break;
        }
        if cx >= x - 0.5 && ch != ' ' {
            let mut g = SmallVec::new();
            g.push(ch);
            out.push(GlyphRequest::ui_text(
                cx,
                y,
                g,
                span,
                color,
                bold,
                false,
                logical_scale,
                None,
            ));
        }
        cx += w;
    }
}
