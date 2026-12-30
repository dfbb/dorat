use dorat_core::Rgb;
use dorat_core::grid::ViewportTransform;
use dorat_core::theme::{
    ChromePalette, GhosttyTheme, SelectionColor, ensure_minimum_contrast, is_nerd_font_symbol,
    no_min_contrast_char,
};
use dorat_vt::{CursorStyle, RenderFrame, UnderlineStyle};
use smallvec::SmallVec;

use crate::box_drawing::{box_drawing_rects, is_procedural_mask_glyph};
use crate::chrome::RectF;
use crate::content_processor::CellSpan;
use crate::text_field::is_wide_ui_char;

use super::{GlyphKind, GlyphRequest, QuadInstance, SnappedGrid, blend_50, lerp_rgb, vt_to_core_rgb};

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
pub(super) fn emit_terminal_grid(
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
