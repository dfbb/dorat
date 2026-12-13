//! Shared GPU scene builder turning `dorat_vt::RenderFrame` + `ChromeLayout` into
//! platform-independent quad, glyph, icon, and hardware-scissored `OverlayLayer`
//! primitives consumed by macOS Metal and Windows D3D11.

use dorat_core::Rgb;
use dorat_core::grid::{MIN_COLS, MIN_ROWS, ViewportTransform};
use dorat_core::icons::{STATUS_FRAMES_PER_STATE, UiIconId, status_icon_frame_index};
use dorat_core::theme::{ChromePalette, GhosttyTheme, SelectionColor};
use dorat_core::workspace::TabAgentStatus;
use dorat_vt::{CursorStyle, RenderFrame, UnderlineStyle};
use smallvec::SmallVec;

use crate::box_drawing::box_drawing_rects;
use crate::chrome::{ChromeButton, ChromeLayout, RectF};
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
            theme,
            default_fg,
            default_bg,
            focused && !suppress_terminal_preedit,
            effective_terminal_preedit,
            &mut bg_quads,
            &mut glyphs,
            &mut overlay_quads,
            &mut overlay_glyphs,
        );
        ime_cursor_rect = term_ime;
    }

    // URL hover 1px accent underline overlays (suppressed while modal is open).
    if chrome.modal.is_none() && !chrome.hovered_url_spans.is_empty() {
        let scaled_cw = tf.cell_w * tf.scale;
        let scaled_ch = tf.cell_h * tf.scale;
        if scaled_cw > 0.0 && scaled_ch > 0.0 {
            let origin_x = vp.x + tf.offset_x;
            let origin_y = vp.y + tf.offset_y;
            let ul_h = (scaled_ch / 14.0).round().max(1.0);
            let ul_color = palette.accent.to_f32_rgba(0.95);
            for span in &chrome.hovered_url_spans {
                if span.col_end <= span.col_start {
                    continue;
                }
                let x = origin_x + f32::from(span.col_start) * scaled_cw;
                let y = origin_y + (f32::from(span.row) + 1.0) * scaled_ch - ul_h - 1.0;
                let w = f32::from(span.col_end - span.col_start) * scaled_cw;
                overlay_quads.push(QuadInstance {
                    x,
                    y: y.max(origin_y),
                    w,
                    h: ul_h,
                    color: ul_color,
                    radius: 0.0,
                });
            }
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
    let ui_scale = (7.5 / safe_cell_w).min(15.5 / safe_cell_h);

    emit_chrome(
        &chrome,
        palette,
        ui_scale,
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
            ui_scale,
            chrome.win_w,
            chrome.win_h,
            &mut overlay_layers,
            &mut ime_cursor_rect,
        );
    }

    if let Some(menu) = &chrome.context_menu {
        emit_context_menu(menu, palette, ui_scale, &mut overlay_layers);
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
        chrome,
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_terminal_grid(
    frame: &RenderFrame,
    vp: RectF,
    tf: &ViewportTransform,
    theme: &GhosttyTheme,
    default_fg: Rgb,
    default_bg: Rgb,
    focused: bool,
    preedit: Option<&str>,
    bg_quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
    overlay_quads: &mut Vec<QuadInstance>,
    overlay_glyphs: &mut Vec<GlyphRequest>,
) -> Option<RectF> {
    let scaled_cw = tf.cell_w * tf.scale;
    let scaled_ch = tf.cell_h * tf.scale;
    if scaled_cw <= 0.0 || scaled_ch <= 0.0 {
        return None;
    }

    let origin_x = vp.x + tf.offset_x;
    let origin_y = vp.y + tf.offset_y;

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

    for row in &frame.rows_data {
        let cy = origin_y + f32::from(row.y) * scaled_ch;
        for (col_idx, cell) in row.cells.iter().enumerate() {
            let col = col_idx as u16;
            let cx = origin_x + f32::from(col) * scaled_cw;
            let span_u8 = cell.cell_span;
            let span_f = f32::from(span_u8.max(1));
            let cell_span_w = scaled_cw * span_f;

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

            // Cell background quad (only emit if non-default or selected/inverse)
            if has_explicit_bg && eff_bg != default_bg {
                bg_quads.push(QuadInstance {
                    x: cx,
                    y: cy,
                    w: scaled_cw,
                    h: scaled_ch,
                    color: eff_bg.to_f32_rgba(1.0),
                    radius: 0.0,
                });
            }

            // Solid block cursor background goes underneath the glyph so text stays sharp.
            let is_cursor_cell = show_cursor && cursor.row == row.y && cursor.col == col;
            if is_cursor_cell && solid_block_cursor {
                let cur_w = if cursor.wide_tail {
                    scaled_cw
                } else {
                    cell_span_w
                };
                bg_quads.push(QuadInstance {
                    x: cx,
                    y: cy,
                    w: cur_w,
                    h: scaled_ch,
                    color: cursor_rgb.to_f32_rgba(1.0),
                    radius: 0.0,
                });
                eff_fg = cursor_text_rgb;
            }

            // Skip spacer tail and invisible cells for decorations / glyphs.
            if span_u8 == 0 || cell.flags.invisible {
                continue;
            }

            emit_cell_decorations(
                cell,
                cx,
                cy,
                cell_span_w,
                scaled_ch,
                span_u8,
                eff_fg,
                bg_quads,
            );

            if cell.grapheme.is_empty() {
                continue;
            }
            if cell.grapheme.len() == 1 {
                let ch = cell.grapheme[0];
                if ch == ' ' || ch == '\0' {
                    continue;
                }
                if let Some(rects) = box_drawing_rects(ch, cell_span_w, scaled_ch) {
                    for r in rects {
                        bg_quads.push(QuadInstance {
                            x: cx + r.x,
                            y: cy + r.y,
                            w: r.w,
                            h: r.h,
                            color: eff_fg.to_f32_rgba(r.alpha),
                            radius: 0.0,
                        });
                    }
                    continue;
                }
            }

            glyphs.push(GlyphRequest {
                x: cx,
                y: cy,
                grapheme: cell.grapheme.clone(),
                cell_span: span_u8,
                color: eff_fg.to_f32_rgba(1.0),
                bold: cell.flags.bold,
                italic: cell.flags.italic,
                scale: tf.scale,
            });
        }
    }

    let mut term_ime_rect = if show_cursor {
        Some(RectF::new(
            origin_x + f32::from(cursor.col) * scaled_cw,
            origin_y + f32::from(cursor.row) * scaled_ch,
            scaled_cw,
            scaled_ch,
        ))
    } else {
        Some(RectF::new(origin_x, origin_y, scaled_cw, scaled_ch))
    };

    // Non-block or unfocused cursor overlays (Bar / Underline / Hollow Block).
    if show_cursor && !solid_block_cursor {
        let cx = origin_x + f32::from(cursor.col) * scaled_cw;
        let cy = origin_y + f32::from(cursor.row) * scaled_ch;
        let cursor_span = frame
            .rows_data
            .get(usize::from(cursor.row))
            .and_then(|r| r.cells.get(usize::from(cursor.col)))
            .map(|c| c.cell_span.max(1))
            .unwrap_or(1);
        let cur_w = if cursor.wide_tail {
            scaled_cw
        } else {
            scaled_cw * f32::from(cursor_span)
        };
        let color = cursor_rgb.to_f32_rgba(1.0);
        let stroke = tf.scale.round().max(1.0);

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
                    y: cy + (scaled_ch - stroke).max(0.0),
                    w: cur_w,
                    h: stroke,
                    color,
                    radius: 0.0,
                });
                overlay_quads.push(QuadInstance {
                    x: cx,
                    y: cy,
                    w: stroke,
                    h: scaled_ch,
                    color,
                    radius: 0.0,
                });
                overlay_quads.push(QuadInstance {
                    x: cx + (cur_w - stroke).max(0.0),
                    y: cy,
                    w: stroke,
                    h: scaled_ch,
                    color,
                    radius: 0.0,
                });
            }
            CursorStyle::Bar => {
                let bar_w = (2.0 * tf.scale).max(1.5);
                overlay_quads.push(QuadInstance {
                    x: cx,
                    y: cy,
                    w: bar_w,
                    h: scaled_ch,
                    color,
                    radius: 0.0,
                });
            }
            CursorStyle::Underline => {
                let ul_h = (2.0 * tf.scale).max(1.5);
                overlay_quads.push(QuadInstance {
                    x: cx,
                    y: cy + (scaled_ch - ul_h).max(0.0),
                    w: cur_w,
                    h: ul_h,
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
        let base_col = if show_cursor { cursor.col } else { 0 };
        let base_row = if show_cursor { cursor.row } else { 0 };
        let mut total_span = 0usize;
        for ch in text.chars() {
            total_span += if is_wide_ui_char(ch) { 2 } else { 1 };
        }
        let box_w = (total_span.max(1) as f32) * scaled_cw;
        let max_x = (vp.right() - box_w).max(origin_x);
        let px = (origin_x + f32::from(base_col) * scaled_cw).min(max_x);
        let py = origin_y + f32::from(base_row) * scaled_ch;

        overlay_quads.push(QuadInstance {
            x: px,
            y: py,
            w: box_w,
            h: scaled_ch,
            color: default_bg.to_f32_rgba(0.96),
            radius: 2.0,
        });
        let ul_h = (1.5 * tf.scale).max(1.0);
        overlay_quads.push(QuadInstance {
            x: px,
            y: py + (scaled_ch - ul_h).max(0.0),
            w: box_w,
            h: ul_h,
            color: default_fg.to_f32_rgba(0.9),
            radius: 0.0,
        });

        let mut gx = px;
        for ch in text.chars() {
            let span = if is_wide_ui_char(ch) { 2u8 } else { 1u8 };
            let mut g = SmallVec::new();
            g.push(ch);
            overlay_glyphs.push(GlyphRequest {
                x: gx,
                y: py,
                grapheme: g,
                cell_span: span,
                color: default_fg.to_f32_rgba(1.0),
                bold: false,
                italic: false,
                scale: tf.scale,
            });
            gx += f32::from(span) * scaled_cw;
        }
        term_ime_rect = Some(RectF::new(px, py, box_w, scaled_ch));
    }

    term_ime_rect
}

#[allow(clippy::too_many_arguments)]
fn emit_cell_decorations(
    cell: &dorat_vt::RenderCell,
    cx: f32,
    cy: f32,
    cell_span_w: f32,
    scaled_ch: f32,
    span_u8: u8,
    eff_fg: Rgb,
    bg_quads: &mut Vec<QuadInstance>,
) {
    let thickness = (scaled_ch / 14.0).round().max(1.0);

    if cell.flags.overline {
        bg_quads.push(QuadInstance {
            x: cx,
            y: cy,
            w: cell_span_w,
            h: thickness,
            color: eff_fg.to_f32_rgba(1.0),
            radius: 0.0,
        });
    }

    if cell.flags.strikethrough {
        let strike_y = cy + (scaled_ch * 0.48).round();
        bg_quads.push(QuadInstance {
            x: cx,
            y: strike_y.min(cy + scaled_ch - thickness),
            w: cell_span_w,
            h: thickness,
            color: eff_fg.to_f32_rgba(1.0),
            radius: 0.0,
        });
    }

    if cell.flags.underline != UnderlineStyle::None {
        let ul_rgb = cell.underline_color.map(vt_to_core_rgb).unwrap_or(eff_fg);
        let ul_color = ul_rgb.to_f32_rgba(1.0);
        let base_y = cy + (scaled_ch - thickness - 1.0).max(0.0);

        match cell.flags.underline {
            UnderlineStyle::None => {}
            UnderlineStyle::Single => {
                bg_quads.push(QuadInstance {
                    x: cx,
                    y: base_y,
                    w: cell_span_w,
                    h: thickness,
                    color: ul_color,
                    radius: 0.0,
                });
            }
            UnderlineStyle::Double => {
                let y1 = (base_y - thickness).max(cy);
                let y2 = (y1 + thickness * 2.0).min(cy + scaled_ch - thickness);
                bg_quads.push(QuadInstance {
                    x: cx,
                    y: y1,
                    w: cell_span_w,
                    h: thickness,
                    color: ul_color,
                    radius: 0.0,
                });
                bg_quads.push(QuadInstance {
                    x: cx,
                    y: y2,
                    w: cell_span_w,
                    h: thickness,
                    color: ul_color,
                    radius: 0.0,
                });
            }
            UnderlineStyle::Dotted => {
                let pitch = (thickness * 2.0).max(2.0);
                let mut ox = 0.0;
                while ox + thickness <= cell_span_w {
                    bg_quads.push(QuadInstance {
                        x: cx + ox,
                        y: base_y,
                        w: thickness,
                        h: thickness,
                        color: ul_color,
                        radius: 0.0,
                    });
                    ox += pitch;
                }
            }
            UnderlineStyle::Dashed => {
                let sp = usize::from(span_u8.max(1));
                let seg_w = cell_span_w / sp as f32;
                let dash_w = (seg_w * 0.6).max(1.0);
                for k in 0..sp {
                    bg_quads.push(QuadInstance {
                        x: cx + k as f32 * seg_w,
                        y: base_y,
                        w: dash_w,
                        h: thickness,
                        color: ul_color,
                        radius: 0.0,
                    });
                }
            }
            UnderlineStyle::Curly => {
                let cycles = f32::from(span_u8.max(1));
                let steps = (cell_span_w.round() as usize).clamp(4, 32);
                let step_w = cell_span_w / steps as f32;
                let amp = (thickness * 1.1).min(scaled_ch * 0.12);
                let center_y = (base_y - amp * 0.5).max(cy);
                for i in 0..steps {
                    let phase =
                        (i as f32 + 0.5) / (steps as f32) * cycles * std::f32::consts::TAU;
                    let wy = (center_y + phase.sin() * amp)
                        .clamp(cy, (cy + scaled_ch - thickness).max(cy));
                    bg_quads.push(QuadInstance {
                        x: cx + i as f32 * step_w,
                        y: wy,
                        w: step_w.max(1.0),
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
    ui_scale: f32,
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
        18.0,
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
                ui_scale,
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
            tab.rect.y + 5.0,
            text_max_w,
            text_color.to_f32_rgba(1.0),
            tab.active,
            0.9,
            ui_scale,
            overlay_glyphs,
        );

        // Close button rendered via Macintosh UI SVG atlas (`UiIconId::Close`)
        let close_sz = 12.0_f32.min(tab.close_rect.w).min(tab.close_rect.h);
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
        17.0,
        overlay_quads,
        overlay_icons,
    );

    if let Some(btn) = &chrome.caption_min {
        emit_caption_button(btn, palette, ui_scale, overlay_quads, overlay_glyphs);
    }
    if let Some(btn) = &chrome.caption_max {
        emit_caption_button(btn, palette, ui_scale, overlay_quads, overlay_glyphs);
    }
    if let Some(btn) = &chrome.caption_close {
        emit_caption_button(btn, palette, ui_scale, overlay_quads, overlay_glyphs);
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
            banner.rect.y + 9.0,
            (banner.restart_button.rect.x - banner.rect.x - 20.0).max(0.0),
            palette.fg.to_f32_rgba(1.0),
            false,
            0.9,
            ui_scale,
            overlay_glyphs,
        );
        emit_button(
            &banner.restart_button,
            palette,
            4.0,
            ui_scale,
            overlay_quads,
            overlay_glyphs,
            overlay_icons,
        );
    }

    // Empty workspace state
    if let Some(empty) = &chrome.empty_state {
        let msg_w = (empty.message.chars().count() as f32) * 7.5;
        let msg_x = (chrome.terminal_viewport.x + (chrome.terminal_viewport.w - msg_w) * 0.5)
            .max(12.0);
        let msg_y = (empty.new_tab_button.rect.y - 26.0).max(chrome.terminal_viewport.y + 8.0);
        emit_ui_text(
            &empty.message,
            msg_x,
            msg_y,
            (chrome.terminal_viewport.w - 24.0).max(0.0),
            palette.fg_muted.to_f32_rgba(1.0),
            false,
            0.95,
            ui_scale,
            overlay_glyphs,
        );
        emit_button(
            &empty.new_tab_button,
            palette,
            6.0,
            ui_scale,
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
            ui_scale,
            overlay_glyphs,
        );
        let mut ny = pop.rect.y + 28.0;
        for notice in &pop.notices {
            emit_ui_text(
                notice,
                pop.rect.x + 12.0,
                ny,
                (pop.rect.w - 24.0).max(0.0),
                palette.fg_muted.to_f32_rgba(1.0),
                false,
                0.82,
                ui_scale,
                overlay_glyphs,
            );
            ny += 18.0;
        }
        for item in &pop.items {
            emit_button(
                item,
                palette,
                5.0,
                ui_scale,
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
    ui_scale: f32,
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
    let header_h = 34.0_f32.min(r.h);
    emit_ui_text(
        &modal.title,
        r.x + 12.0,
        r.y + ((header_h - 14.0) * 0.5).max(4.0),
        (r.w - 48.0).max(0.0),
        palette.fg.to_f32_rgba(1.0),
        true,
        0.96,
        ui_scale,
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
            ui_scale,
            &mut base.quads,
            &mut base.glyphs,
            &mut base.icons,
        );
    }

    for card in &modal.static_cards {
        emit_section_card(card, palette, ui_scale, &mut base.quads, &mut base.glyphs);
    }
    for bar in &modal.static_progress_bars {
        emit_modal_progress_bar(bar, palette, &mut base.quads);
    }
    for lbl in &modal.static_labels {
        emit_modal_label(lbl, palette, ui_scale, &mut base.glyphs);
    }
    for btn in &modal.static_buttons {
        emit_modal_button(
            btn,
            palette,
            ui_scale,
            &mut base.quads,
            &mut base.glyphs,
            &mut base.icons,
        );
    }
    for tf in &modal.static_fields {
        let caret = emit_modal_text_field(
            tf,
            palette,
            ui_scale,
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
                ui_scale,
                &mut scroll_layer.quads,
                &mut scroll_layer.glyphs,
            );
        }
        for bar in &modal.scroll_progress_bars {
            emit_modal_progress_bar(bar, palette, &mut scroll_layer.quads);
        }
        for lbl in &modal.scroll_labels {
            emit_modal_label(lbl, palette, ui_scale, &mut scroll_layer.glyphs);
        }
        for btn in &modal.scroll_buttons {
            emit_modal_button(
                btn,
                palette,
                ui_scale,
                &mut scroll_layer.quads,
                &mut scroll_layer.glyphs,
                &mut scroll_layer.icons,
            );
        }
        for tf in &modal.scroll_fields {
            let caret = emit_modal_text_field(
                tf,
                palette,
                ui_scale,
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
            emit_swatch_card(
                sw,
                palette,
                ui_scale,
                &mut scroll_layer.quads,
                &mut scroll_layer.glyphs,
            );
        }
        for fr in &modal.scroll_font_rows {
            emit_font_row(
                fr,
                palette,
                ui_scale,
                &mut scroll_layer.quads,
                &mut scroll_layer.glyphs,
            );
        }
        for tile in &modal.scroll_icon_tiles {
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
            ui_scale,
            &mut preview_layer.glyphs,
        );
        let samples = [
            "fn dorat(n: usize) -> bool {",
            "  let ok = n != 0 && 0O1lI == 1;",
            "  println!(\"[] {} () => >= <=\");",
            "  // 中文混排终端字体预览 123456",
            "}",
        ];
        let mut sy = pr.y + 36.0;
        for line in samples {
            if sy + 16.0 > pr.bottom() {
                break;
            }
            emit_ui_text(
                line,
                pr.x + pad,
                sy,
                mw,
                palette.fg.to_f32_rgba(1.0),
                false,
                0.92,
                ui_scale,
                &mut preview_layer.glyphs,
            );
            sy += 20.0;
        }
        overlay_layers.push(preview_layer);
    }
}

fn emit_context_menu(
    menu: &ContextMenuLayout,
    palette: &ChromePalette,
    ui_scale: f32,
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
            item.rect.y + ((item.rect.h - 14.0) * 0.5).max(2.0),
            (item.rect.w - 36.0).max(0.0),
            palette.fg.to_f32_rgba(1.0),
            item.hovered,
            0.9,
            ui_scale,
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
    ui_scale: f32,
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
            ui_scale,
            glyphs,
        );
    }
}

fn emit_modal_label(
    lbl: &ModalLabelVisual,
    palette: &ChromePalette,
    ui_scale: f32,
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
        ui_scale,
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
    ui_scale: f32,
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
        let box_sz = 14.0_f32.min(btn.rect.h.max(0.0));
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
            emit_ui_text(
                "\u{2713}",
                box_x + 2.5,
                box_y + ((box_sz - 12.0) * 0.5).max(0.0),
                box_sz,
                check_fg,
                true,
                0.82,
                ui_scale,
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
            btn.rect.y + ((btn.rect.h - 14.0) * 0.5).max(2.0),
            (btn.rect.right() - text_x - 4.0).max(0.0),
            fg,
            false,
            0.85,
            ui_scale,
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
    let label_w: f32 = btn
        .label
        .chars()
        .map(|ch| {
            let span = if is_wide_ui_char(ch) { 2.0 } else { 1.0 };
            7.5 * label_scale * span
        })
        .sum();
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
        btn.rect.y + ((btn.rect.h - 14.0) * 0.5).max(2.0),
        (btn.rect.right() - text_x - 6.0).max(0.0),
        fg,
        btn.active,
        0.86,
        ui_scale,
        glyphs,
    );
}

fn emit_modal_text_field(
    tf: &ModalTextFieldVisual,
    palette: &ChromePalette,
    ui_scale: f32,
    quads: &mut Vec<QuadInstance>,
    glyphs: &mut Vec<GlyphRequest>,
    icons: &mut Vec<IconInstance>,
) -> RectF {
    let caret = emit_text_field(
        tf.rect,
        &tf.field,
        tf.focused,
        palette,
        ui_scale,
        quads,
        glyphs,
    );
    if let Some(rev) = &tf.reveal_button {
        emit_modal_button(rev, palette, ui_scale, quads, glyphs, icons);
    }
    caret
}

fn emit_text_field(
    rect: RectF,
    field: &TextFieldState,
    focused: bool,
    palette: &ChromePalette,
    ui_scale: f32,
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
    let char_adv = 7.5 * logical_scale;
    let text_y = rect.y + ((rect.h - 14.0) * 0.5).max(2.0);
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
        emit_ui_text(
            &field.placeholder,
            inner_x,
            text_y,
            inner_w,
            palette.fg_muted.to_f32_rgba(0.65),
            false,
            logical_scale,
            ui_scale,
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
            ui_scale,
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
    ui_scale: f32,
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

    let badge = sw.mode_badge.as_str();
    let badge_w = crate::text_field::measure_str_width(badge, 7.5 * 0.78)
        .clamp(32.0, (sw.rect.w * 0.42).max(32.0));
    emit_ui_text(
        &sw.swatch.name,
        sw.rect.x + 8.0,
        sw.rect.y + 6.0,
        (sw.rect.w - badge_w - 20.0).max(0.0),
        sw.swatch.fg.to_f32_rgba(1.0),
        sw.selected,
        0.86,
        ui_scale,
        glyphs,
    );
    emit_ui_text(
        badge,
        (sw.rect.right() - badge_w - 8.0).max(sw.rect.x + 8.0),
        sw.rect.y + 6.0,
        badge_w + 4.0,
        sw.swatch.cursor.to_f32_rgba(0.9),
        false,
        0.78,
        ui_scale,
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
    ui_scale: f32,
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
        fr.rect.y + ((fr.rect.h - 14.0) * 0.5).max(2.0),
        (fr.rect.w - 16.0).max(0.0),
        palette.fg.to_f32_rgba(1.0),
        fr.selected,
        0.88,
        ui_scale,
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
    ui_scale: f32,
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
        btn.rect.y + ((btn.rect.h - 14.0) * 0.5).max(2.0),
        (btn.rect.right() - text_x - 6.0).max(0.0),
        fg,
        btn.active,
        0.9,
        ui_scale,
        overlay_glyphs,
    );
}

fn emit_caption_button(
    btn: &ChromeButton,
    palette: &ChromePalette,
    ui_scale: f32,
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
    emit_ui_text(
        &btn.label,
        btn.rect.x + (btn.rect.w * 0.5 - 4.0).max(4.0),
        btn.rect.y + ((btn.rect.h - 14.0) * 0.5).max(2.0),
        btn.rect.w,
        fg,
        false,
        0.95,
        ui_scale,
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
    ui_scale: f32,
    out: &mut Vec<GlyphRequest>,
) {
    emit_scrolled_ui_text(text, x, y, max_w, 0.0, color, bold, logical_scale, ui_scale, out);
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
    ui_scale: f32,
    out: &mut Vec<GlyphRequest>,
) {
    if max_w <= 2.0 || text.is_empty() {
        return;
    }
    let advance = 7.5 * logical_scale;
    let glyph_scale = logical_scale * ui_scale;
    let mut cx = x - scroll_x;
    let limit = x + max_w;
    for ch in text.chars() {
        let span = if is_wide_ui_char(ch) { 2u8 } else { 1u8 };
        let w = advance * f32::from(span);
        if cx + w > limit {
            break;
        }
        if cx >= x - 0.5 && ch != ' ' {
            let mut g = SmallVec::new();
            g.push(ch);
            out.push(GlyphRequest {
                x: cx,
                y,
                grapheme: g,
                cell_span: span,
                color,
                bold,
                italic: false,
                scale: glyph_scale,
            });
        }
        cx += w;
    }
}
