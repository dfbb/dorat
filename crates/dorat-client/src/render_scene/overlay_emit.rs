use dorat_core::theme::ChromePalette;

use crate::chrome::{RectF, UiMetrics};
use crate::modals::{
    ContextMenuItemLayout, ContextMenuLayout, ModalButtonVisual, ModalFontRowVisual,
    ModalIconTileVisual, ModalLabelVisual, ModalLayout, ModalProgressBarVisual, ModalSectionCard,
    ModalSwatchCardVisual, ModalTextFieldVisual,
};
use crate::text_field::TextFieldState;

use super::{
    IconAtlasKind, IconInstance, OverlayLayer, QuadInstance, UiRenderMetrics, UiTextRun,
    center_ui_text_y,
};
use super::chrome_emit::{
    emit_scrolled_ui_text, emit_terminal_preview_text, emit_ui_text, emit_ui_text_no_ellipsis,
};

pub(super) fn emit_modal(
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

pub(super) fn emit_context_menu(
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

pub(super) fn emit_text_field(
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
