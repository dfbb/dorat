use dorat_core::icons::UiIconId;
use dorat_core::theme::ChromePalette;
use dorat_core::workspace::TabStatusIcon;
use smallvec::SmallVec;

use crate::chrome::{ChromeButton, ChromeLayout, RectF};
use crate::text_field::is_wide_ui_char;

use super::{
    GlyphRequest, IconAtlasKind, IconInstance, OverlayLayer, QuadInstance, UiRenderMetrics,
    UiTextRun, center_ui_text_y, tab_status_anim_frame_at_elapsed_scaled,
};
use super::overlay_emit::emit_text_field;

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_chrome(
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
pub(super) fn emit_ui_text(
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
pub(super) fn emit_ui_text_no_ellipsis(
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
pub(super) fn emit_terminal_preview_text(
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
pub(super) fn emit_scrolled_ui_text(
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
