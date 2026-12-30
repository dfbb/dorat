use dorat_core::config::is_bundled_font_name;
use dorat_core::i18n::{Language, StrKey, t, tf};
use dorat_core::icons::{
    DEFAULT_WORKSPACE_ICON_ID, UiIconId, WORKSPACE_ICONS, resolve_workspace_icon,
};
use dorat_core::keybindings::KeyActionId;

use crate::chrome::{HitTarget, RectF};
use crate::render_scene::UiFontMetrics;
use crate::text_field::TextFieldState;

use super::{
    FontBrowserTarget, ModalAction, ModalButtonVisual, ModalFontRowVisual, ModalIconTileVisual,
    ModalLabelVisual, ModalLayout, ModalLayoutInput, ModalSwatchCardVisual, ModalTextFieldVisual,
    ThemeFilter, ThemeSwatchPreview, clamp_modal_rect, is_modal_hovered,
    measure_button_width_scaled,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn build_theme_browser_modal(
    input: &ModalLayoutInput<'_>,
    search: &TextFieldState,
    search_focused: bool,
    filter: ThemeFilter,
    show_more: bool,
    raw_scroll_y: f32,
    preview_theme: &str,
    swatches: &[ThemeSwatchPreview],
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let modal_scale = ui.scale.clamp(1.0, 1.55);
    let modal_rect = clamp_modal_rect(
        640.0 * modal_scale,
        480.0 * modal_scale,
        input.win_w,
        input.win_h,
    );
    let header_h = ui.header_h.min(modal_rect.h);
    let footer_h = ui.footer_h.min((modal_rect.h - header_h).max(0.0));
    let pad = 10.0_f32;
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = (header_h - 12.0).clamp(22.0, 32.0);
    let close_button = (modal_rect.w >= 40.0 && header_h >= 24.0).then(|| ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - close_sz - 8.0,
            modal_rect.y + (header_h - close_sz) * 0.5,
            close_sz,
            close_sz,
        ),
        label: String::new(),
        target: ModalAction::ThemeBrowserCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::ThemeBrowserCancel),
        danger: false,
        ui_icon: Some(UiIconId::Close),
        checkbox: None,
    });

    let mut static_fields = Vec::new();
    let mut static_buttons = Vec::new();
    let mut y = modal_rect.y + header_h + 4.0;

    // Search field
    let search_h = (ui.field_h - 2.0).max(24.0);
    static_fields.push(ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, y, inner_w, search_h),
        field: search.clone(),
        focused: search_focused,
        target: ModalAction::ThemeBrowserFocusSearch,
        reveal_button: None,
    });
    y += search_h + 6.0;

    // Filter bar: [All] [Dark] [Light] spanning full `inner_w` cleanly.
    let bar_h = (ui.btn_h - 4.0).max(22.0);
    let gap = 4.0_f32;
    let filters = [
        (ThemeFilter::All, t(lang, StrKey::ModalThemesFilterAll)),
        (ThemeFilter::Dark, t(lang, StrKey::ModalThemesFilterDark)),
        (ThemeFilter::Light, t(lang, StrKey::ModalThemesFilterLight)),
    ];
    let fw = ((inner_w - gap * 2.0) / 3.0).max(0.0);
    for (i, (f, lbl)) in filters.iter().enumerate() {
        let act = ModalAction::ThemeBrowserSetFilter(*f);
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(modal_rect.x + pad + (i as f32) * (fw + gap), y, fw, bar_h),
            label: (*lbl).to_string(),
            target: act.clone(),
            enabled: true,
            active: *f == filter,
            hovered: is_modal_hovered(input.hovered_target, &act),
            danger: false,
            ui_icon: None,
            checkbox: None,
        });
    }
    y += bar_h + 6.0;

    let foot_y = modal_rect.bottom() - footer_h;
    let vp_h = (foot_y - y - 4.0).max(0.0);
    let scroll_viewport = RectF::new(modal_rect.x + pad, y, inner_w, vp_h);

    let query = search.text.trim().to_ascii_lowercase();
    let is_swatch_selected = |name: &str| -> bool {
        preview_theme == name || preview_theme.contains(&format!(":{name}"))
    };
    let mut filtered: Vec<&ThemeSwatchPreview> = Vec::new();
    let mut hidden_more_count: usize = 0;
    for s in swatches {
        let mode_ok = match filter {
            ThemeFilter::All => true,
            ThemeFilter::Dark => s.is_dark,
            ThemeFilter::Light => !s.is_dark,
        };
        let query_ok = query.is_empty() || s.name.to_ascii_lowercase().contains(&query);
        if !(mode_ok && query_ok) {
            continue;
        }
        if show_more || s.is_curated || is_swatch_selected(&s.name) {
            filtered.push(s);
        } else {
            hidden_more_count += 1;
        }
    }

    let list_w = (scroll_viewport.w - 10.0).max(0.0);
    let cols: usize = if list_w >= 400.0 { 2 } else { 1 };
    let card_gap = 6.0_f32;
    let card_w = ((list_w - card_gap * (cols as f32 - 1.0)) / cols as f32).max(0.0);
    let card_h = (ui.cell_h * 0.86 + 34.0).round().max(54.0);

    let rows_count = filtered.len().div_ceil(cols);
    let content_h = if rows_count == 0 {
        ui.row_h
    } else {
        (rows_count as f32) * card_h + ((rows_count.saturating_sub(1)) as f32) * card_gap
    };
    let max_scroll = (content_h - scroll_viewport.h).max(0.0);
    let clamped_scroll = if raw_scroll_y.is_finite() {
        raw_scroll_y.clamp(0.0, max_scroll)
    } else {
        0.0
    };

    let mut scroll_swatches = Vec::with_capacity(filtered.len());
    for (idx, sw) in filtered.iter().enumerate() {
        let r = idx / cols;
        let c = idx % cols;
        let sx = scroll_viewport.x + (c as f32) * (card_w + card_gap);
        let sy = scroll_viewport.y + (r as f32) * (card_h + card_gap) - clamped_scroll;
        let act = ModalAction::ThemeBrowserSelectPreview(sw.name.clone());
        let selected = is_swatch_selected(&sw.name);
        scroll_swatches.push(ModalSwatchCardVisual {
            rect: RectF::new(sx, sy, card_w, card_h),
            swatch: (*sw).clone(),
            selected,
            hovered: is_modal_hovered(input.hovered_target, &act),
            target: act,
        });
    }

    // Footer buttons
    let btn_h = ui.btn_h.min((footer_h - 6.0).max(0.0));
    let btn_y = foot_y + (footer_h - btn_h) * 0.5;
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let apply_lbl = t(lang, StrKey::CommonApply);
    let max_each = (modal_rect.w * 0.34).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 78.0, max_each, ui_char_w);
    let apply_w = measure_button_width_scaled(apply_lbl, false, 78.0, max_each, ui_char_w);
    let cancel_x = modal_rect.right() - apply_w - cancel_w - 16.0;

    if hidden_more_count > 0 {
        let count_str = hidden_more_count.to_string();
        let more_lbl = tf(lang, StrKey::ModalThemesMore, &[("count", &count_str)]);
        let avail_left = (cancel_x - (modal_rect.x + pad) - 8.0).max(0.0);
        if avail_left >= 56.0 {
            let more_w = measure_button_width_scaled(&more_lbl, false, 96.0, avail_left, ui_char_w);
            let act = ModalAction::ThemeBrowserShowMore;
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad, btn_y, more_w, btn_h),
                label: more_lbl,
                target: act.clone(),
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &act),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
        }
    }

    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(cancel_x, btn_y, cancel_w, btn_h),
        label: cancel_lbl.to_string(),
        target: ModalAction::ThemeBrowserCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::ThemeBrowserCancel),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - apply_w - 10.0, btn_y, apply_w, btn_h),
        label: apply_lbl.to_string(),
        target: ModalAction::ThemeBrowserConfirm,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::ThemeBrowserConfirm),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalThemesTitle).to_string(),
        close_button,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels: Vec::new(),
        static_buttons,
        static_fields,
        scroll_viewport: Some(scroll_viewport),
        scroll_content_h: content_h,
        scroll_y: clamped_scroll,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches,
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles: Vec::new(),
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
        font_preview_use_ui_font: false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_font_browser_modal(
    input: &ModalLayoutInput<'_>,
    target: FontBrowserTarget,
    search: &TextFieldState,
    search_focused: bool,
    raw_scroll_y: f32,
    available_fonts: &[String],
    preview_font: &str,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let modal_scale = ui.scale.clamp(1.0, 1.55);
    let modal_rect = clamp_modal_rect(
        640.0 * modal_scale,
        440.0 * modal_scale,
        input.win_w,
        input.win_h,
    );
    let header_h = ui.header_h.min(modal_rect.h);
    let footer_h = ui.footer_h.min((modal_rect.h - header_h).max(0.0));
    let pad = 10.0_f32;
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = (header_h - 12.0).clamp(22.0, 32.0);
    let close_button = (modal_rect.w >= 40.0 && header_h >= 24.0).then(|| ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - close_sz - 8.0,
            modal_rect.y + (header_h - close_sz) * 0.5,
            close_sz,
            close_sz,
        ),
        label: String::new(),
        target: ModalAction::FontBrowserCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontBrowserCancel),
        danger: false,
        ui_icon: Some(UiIconId::Close),
        checkbox: None,
    });

    let mut static_fields = Vec::new();
    let mut static_buttons = Vec::new();
    let mut y = modal_rect.y + header_h + 4.0;

    let search_h = (ui.field_h - 2.0).max(24.0);
    static_fields.push(ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, y, inner_w, search_h),
        field: search.clone(),
        focused: search_focused,
        target: ModalAction::FontBrowserFocusSearch,
        reveal_button: None,
    });
    y += search_h + 6.0;

    let foot_y = modal_rect.bottom() - footer_h;
    let body_h = (foot_y - y - 4.0).max(0.0);
    let split = inner_w >= 420.0;
    let (scroll_viewport, font_preview_rect) = if split {
        let left_w = (inner_w * 0.45).max(120.0);
        let right_x = modal_rect.x + pad + left_w + 8.0;
        let right_w = (inner_w - left_w - 8.0).max(0.0);
        (
            RectF::new(modal_rect.x + pad, y, left_w, body_h),
            Some(RectF::new(right_x, y, right_w, body_h)),
        )
    } else {
        (RectF::new(modal_rect.x + pad, y, inner_w, body_h), None)
    };

    let query = search.text.trim().to_ascii_lowercase();
    let mut bundled_fonts: Vec<&String> = Vec::new();
    let mut system_fonts: Vec<&String> = Vec::new();
    for name in available_fonts {
        if !query.is_empty() && !name.to_ascii_lowercase().contains(&query) {
            continue;
        }
        if is_bundled_font_name(name) {
            bundled_fonts.push(name);
        } else {
            system_fonts.push(name);
        }
    }

    let row_h = ui.btn_h;
    let gap = 4.0_f32;
    let section_h = ui.section_h;
    let section_gap = 6.0_f32;
    let mut total_h = 0.0_f32;
    if !bundled_fonts.is_empty() {
        total_h += section_h
            + (bundled_fonts.len() as f32) * row_h
            + (bundled_fonts.len().saturating_sub(1) as f32) * gap;
    }
    if !system_fonts.is_empty() {
        if !bundled_fonts.is_empty() {
            total_h += section_gap;
        }
        total_h += section_h
            + (system_fonts.len() as f32) * row_h
            + (system_fonts.len().saturating_sub(1) as f32) * gap;
    }
    let content_h = if total_h <= 0.0 { ui.row_h } else { total_h };
    let max_scroll = (content_h - scroll_viewport.h).max(0.0);
    let clamped_scroll = if raw_scroll_y.is_finite() {
        raw_scroll_y.clamp(0.0, max_scroll)
    } else {
        0.0
    };

    let row_w = (scroll_viewport.w - 10.0).max(0.0);
    let mut scroll_labels = Vec::new();
    let mut scroll_font_rows = Vec::with_capacity(bundled_fonts.len() + system_fonts.len());
    let mut cursor_y = 0.0_f32;

    if !bundled_fonts.is_empty() {
        scroll_labels.push(ModalLabelVisual {
            x: scroll_viewport.x + 2.0,
            y: scroll_viewport.y + cursor_y + 2.0 - clamped_scroll,
            max_w: row_w,
            text: t(lang, StrKey::ModalFontsSectionBuiltIn).to_string(),
            bold: true,
            muted: true,
            danger: false,
            scale: 0.78,
        });
        cursor_y += section_h;
        for (idx, font_name) in bundled_fonts.iter().enumerate() {
            let ry = scroll_viewport.y + cursor_y - clamped_scroll;
            let act = ModalAction::FontBrowserSelectPreview((*font_name).clone());
            scroll_font_rows.push(ModalFontRowVisual {
                rect: RectF::new(scroll_viewport.x, ry, row_w, row_h),
                font_name: (*font_name).clone(),
                selected: font_name.eq_ignore_ascii_case(preview_font),
                hovered: is_modal_hovered(input.hovered_target, &act),
                target: act,
            });
            cursor_y += row_h;
            if idx + 1 < bundled_fonts.len() {
                cursor_y += gap;
            }
        }
    }

    if !system_fonts.is_empty() {
        if !bundled_fonts.is_empty() {
            cursor_y += section_gap;
        }
        scroll_labels.push(ModalLabelVisual {
            x: scroll_viewport.x + 2.0,
            y: scroll_viewport.y + cursor_y + 2.0 - clamped_scroll,
            max_w: row_w,
            text: t(lang, StrKey::ModalFontsSectionSystem).to_string(),
            bold: true,
            muted: true,
            danger: false,
            scale: 0.78,
        });
        cursor_y += section_h;
        for (idx, font_name) in system_fonts.iter().enumerate() {
            let ry = scroll_viewport.y + cursor_y - clamped_scroll;
            let act = ModalAction::FontBrowserSelectPreview((*font_name).clone());
            scroll_font_rows.push(ModalFontRowVisual {
                rect: RectF::new(scroll_viewport.x, ry, row_w, row_h),
                font_name: (*font_name).clone(),
                selected: font_name.eq_ignore_ascii_case(preview_font),
                hovered: is_modal_hovered(input.hovered_target, &act),
                target: act,
            });
            cursor_y += row_h;
            if idx + 1 < system_fonts.len() {
                cursor_y += gap;
            }
        }
    }

    let btn_h = ui.btn_h.min((footer_h - 6.0).max(0.0));
    let btn_y = foot_y + (footer_h - btn_h) * 0.5;
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let apply_lbl = t(lang, StrKey::CommonApply);
    let max_each = (modal_rect.w * 0.44).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 84.0, max_each, ui_char_w);
    let apply_w = measure_button_width_scaled(apply_lbl, false, 84.0, max_each, ui_char_w);
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - apply_w - cancel_w - 16.0,
            btn_y,
            cancel_w,
            btn_h,
        ),
        label: cancel_lbl.to_string(),
        target: ModalAction::FontBrowserCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontBrowserCancel),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - apply_w - 10.0, btn_y, apply_w, btn_h),
        label: apply_lbl.to_string(),
        target: ModalAction::FontBrowserConfirm,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontBrowserConfirm),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });

    let (title, font_preview_size, font_preview_use_ui_font) = match target {
        FontBrowserTarget::Terminal => (
            t(lang, StrKey::ModalFontsTitle).to_string(),
            input.config.font_size,
            false,
        ),
        FontBrowserTarget::Ui => (
            t(lang, StrKey::ModalUiFontsTitle).to_string(),
            input.config.ui_font_size,
            true,
        ),
    };

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title,
        close_button,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels: Vec::new(),
        static_buttons,
        static_fields,
        scroll_viewport: Some(scroll_viewport),
        scroll_content_h: content_h,
        scroll_y: clamped_scroll,
        scroll_cards: Vec::new(),
        scroll_labels,
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows,
        scroll_icon_tiles: Vec::new(),
        font_preview_rect,
        font_preview_name: Some(preview_font.to_string()),
        font_preview_size,
        font_preview_use_ui_font,
    }
}

fn format_workspace_icon_caption(
    meta: &dorat_core::icons::WorkspaceIconMeta,
    lang: Language,
) -> String {
    // Per Decision 3B: the 64 preset icon names & 8 categories remain untranslated English.
    if meta.id == DEFAULT_WORKSPACE_ICON_ID {
        tf(
            lang,
            StrKey::ModalIconSummaryDefault,
            &[("name", meta.label), ("category", meta.category)],
        )
    } else {
        tf(
            lang,
            StrKey::ModalIconSummary,
            &[("name", meta.label), ("category", meta.category)],
        )
    }
}

pub(super) fn build_workspace_icon_picker_modal(
    input: &ModalLayoutInput<'_>,
    workspace_id: &str,
    workspace_name: &str,
    current_icon: &str,
    raw_scroll_y: f32,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let modal_scale = ui.scale.clamp(1.0, 1.45);
    let modal_rect = clamp_modal_rect(
        404.0 * modal_scale,
        468.0 * modal_scale,
        input.win_w,
        input.win_h,
    );
    let pad = 12.0_f32;
    let header_h = ui.header_h.min(modal_rect.h);
    let caption_h = (ui.label_row_h + 2.0).max(22.0);
    let footer_h = (ui.footer_h + 2.0).max(40.0).min((modal_rect.h - header_h).max(0.0));
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = (header_h - 12.0).clamp(22.0, 32.0);
    let close_button = (modal_rect.w >= 40.0 && header_h >= 24.0).then(|| ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - close_sz - 8.0,
            modal_rect.y + (header_h - close_sz) * 0.5,
            close_sz,
            close_sz,
        ),
        label: String::new(),
        target: ModalAction::WorkspaceIconPickerCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceIconPickerCancel),
        danger: false,
        ui_icon: Some(UiIconId::Close),
        checkbox: None,
    });

    let current_meta = resolve_workspace_icon(current_icon);
    let hovered_meta = match input.hovered_target {
        Some(HitTarget::ModalItem(ModalAction::WorkspaceIconPickerSelect(hid, icon_id)))
            if hid == workspace_id =>
        {
            Some(resolve_workspace_icon(icon_id))
        }
        _ => None,
    };
    let active_meta = hovered_meta.unwrap_or(current_meta);

    let static_labels = vec![ModalLabelVisual {
        x: modal_rect.x + pad,
        y: modal_rect.y + header_h + 6.0,
        max_w: inner_w,
        text: format_workspace_icon_caption(active_meta, lang),
        bold: false,
        muted: true,
        danger: false,
        scale: 0.84,
    }];

    let vp_y = modal_rect.y + header_h + caption_h + 6.0;
    let vp_bottom = (modal_rect.bottom() - footer_h).max(vp_y);
    let vp = RectF::new(
        modal_rect.x + pad,
        vp_y,
        inner_w,
        (vp_bottom - vp_y).max(0.0),
    );

    let grid_cols: usize = if vp.w >= 260.0 { 8 } else { 4 };
    let tile_gap = 6.0_f32;
    let scrollbar_reserve = 8.0_f32;
    let grid_w = (vp.w - scrollbar_reserve).max(40.0);
    let tile_sz = ((grid_w - tile_gap * (grid_cols as f32 - 1.0)) / grid_cols as f32).clamp(24.0, 38.0);
    let total_grid_w = (grid_cols as f32) * tile_sz + (grid_cols.saturating_sub(1) as f32) * tile_gap;
    let grid_x0 = vp.x + ((grid_w - total_grid_w) * 0.5).max(0.0);
    let grid_rows = WORKSPACE_ICONS.len().div_ceil(grid_cols);
    let scroll_content_h =
        4.0 + (grid_rows as f32) * tile_sz + (grid_rows.saturating_sub(1) as f32) * tile_gap + 4.0;

    let max_scroll = (scroll_content_h - vp.h).max(0.0);
    let clamped_scroll = if raw_scroll_y.is_finite() {
        raw_scroll_y.clamp(0.0, max_scroll)
    } else {
        0.0
    };

    let mut scroll_icon_tiles = Vec::with_capacity(WORKSPACE_ICONS.len());
    for (idx, meta) in WORKSPACE_ICONS.iter().enumerate() {
        let row_i = idx / grid_cols;
        let col_i = idx % grid_cols;
        let tx = grid_x0 + (col_i as f32) * (tile_sz + tile_gap);
        let ty = vp.y + 4.0 + (row_i as f32) * (tile_sz + tile_gap) - clamped_scroll;
        let target = ModalAction::WorkspaceIconPickerSelect(
            workspace_id.to_string(),
            meta.id.to_string(),
        );
        scroll_icon_tiles.push(ModalIconTileVisual {
            rect: RectF::new(tx, ty, tile_sz, tile_sz),
            icon_index: meta.index,
            label: meta.label.to_string(),
            category: meta.category.to_string(),
            selected: current_meta.id == meta.id,
            hovered: is_modal_hovered(input.hovered_target, &target),
            target,
        });
    }

    let btn_h = ui.btn_h.min((footer_h - 8.0).max(0.0));
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let btn_w = measure_button_width_scaled(cancel_lbl, false, 88.0, inner_w, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 8.0).max(vp.bottom() + 4.0);
    let static_buttons = vec![ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - btn_w - 12.0, btn_y, btn_w, btn_h),
        label: cancel_lbl.to_string(),
        target: ModalAction::WorkspaceIconPickerCancel,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceIconPickerCancel),
        danger: false,
        ui_icon: None,
        checkbox: None,
    }];

    let unnamed_en = "(Unnamed)";
    let unnamed_loc = t(lang, StrKey::CommonUnnamed);
    let title = if workspace_name.trim().is_empty()
        || workspace_name == unnamed_en
        || workspace_name == unnamed_loc
    {
        t(lang, StrKey::ModalChooseIconTitle).to_string()
    } else {
        tf(
            lang,
            StrKey::ModalChooseIconForWorkspace,
            &[("name", workspace_name)],
        )
    };

    ModalLayout {
        backdrop_dismissible: true,
        modal_rect,
        title,
        close_button,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: Some(vp),
        scroll_content_h,
        scroll_y: clamped_scroll,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles,
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
        font_preview_use_ui_font: false,
    }
}

/// Filters all 50 `KeyActionId` actions case-insensitively across both the localized label
/// and English alias (`action.label()`), ranking substring matches ahead of subsequence matches
/// and breaking ties by canonical registry order (`KeyActionId::ALL`).
pub fn filter_command_palette_actions(query: &str, lang: Language) -> Vec<KeyActionId> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return KeyActionId::ALL.to_vec();
    }
    let is_subsequence = |needle: &str, haystack: &str| -> bool {
        let mut h = haystack.chars();
        for nc in needle.chars() {
            if !h.any(|hc| hc == nc) {
                return false;
            }
        }
        true
    };
    let mut ranked: Vec<(u8, usize, KeyActionId)> = Vec::new();
    for (idx, action) in KeyActionId::ALL.into_iter().enumerate() {
        let loc = t(lang, action.str_key()).to_lowercase();
        let alias = action.label().to_lowercase();
        if loc.contains(&q) || alias.contains(&q) {
            ranked.push((0, idx, action));
        } else if is_subsequence(&q, &loc) || is_subsequence(&q, &alias) {
            ranked.push((1, idx, action));
        }
    }
    ranked.sort_unstable_by_key(|&(tier, idx, _)| (tier, idx));
    ranked.into_iter().map(|(_, _, action)| action).collect()
}

pub(super) fn build_command_palette_modal(
    input: &ModalLayoutInput<'_>,
    field: &TextFieldState,
    selected: usize,
    scroll_y: f32,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let desired_w = (540.0 * ui.scale.clamp(1.0, 1.35)).max(420.0);
    let desired_h = (420.0 * ui.scale.clamp(1.0, 1.25)).max(280.0);
    let modal_rect = clamp_modal_rect(desired_w, desired_h, input.win_w, input.win_h);
    let pad = 12.0_f32;
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let header_h = ui.header_h;
    let search_h = (ui.field_h - 2.0).max(26.0);
    let y0 = modal_rect.y + header_h + 6.0;
    let static_fields = vec![ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, y0, inner_w, search_h),
        field: field.clone(),
        focused: true,
        target: ModalAction::CommandPaletteFocusField,
        reveal_button: None,
    }];

    let vp_y = y0 + search_h + 8.0;
    let vp_h = (modal_rect.bottom() - pad - vp_y).max(0.0);
    let scroll_viewport = Some(RectF::new(modal_rect.x + pad, vp_y, inner_w, vp_h));
    let filtered = filter_command_palette_actions(&field.text, lang);
    let row_h = (ui.row_h + 2.0).max(26.0);
    let gap = 2.0_f32;
    let content_h = (filtered.len() as f32) * (row_h + gap);
    let max_scroll = (content_h - vp_h).max(0.0);
    let clamped_scroll = scroll_y.clamp(0.0, max_scroll);
    let vp_x = modal_rect.x + pad;
    let mut scroll_buttons = Vec::with_capacity(filtered.len());
    let mut cy = 0.0_f32;
    for (idx, action) in filtered.into_iter().enumerate() {
        let loc = t(lang, action.str_key());
        let alias = action.label();
        let binding = input
            .config
            .keybindings
            .get(action)
            .map(|b| b.format_display(input.is_macos))
            .unwrap_or_default();
        let label = if loc == alias {
            if binding.is_empty() {
                loc.to_string()
            } else {
                format!("{loc}  [{binding}]")
            }
        } else if binding.is_empty() {
            format!("{loc} ({alias})")
        } else {
            format!("{loc} ({alias})  [{binding}]")
        };
        let target = ModalAction::CommandPaletteExecute(action);
        scroll_buttons.push(ModalButtonVisual {
            rect: RectF::new(vp_x, vp_y + cy - clamped_scroll, inner_w, row_h),
            label,
            target: target.clone(),
            enabled: true,
            active: idx == selected,
            hovered: is_modal_hovered(input.hovered_target, &target),
            danger: false,
            ui_icon: None,
            checkbox: None,
        });
        cy += row_h + gap;
    }

    ModalLayout {
        backdrop_dismissible: true,
        modal_rect,
        title: t(lang, KeyActionId::CommandPalette.str_key()).to_string(),
        close_button: Some(ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - 32.0, modal_rect.y + 6.0, 24.0, 24.0),
            label: "×".to_string(),
            target: ModalAction::CommandPaletteClose,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::CommandPaletteClose),
            danger: false,
            ui_icon: None,
            checkbox: None,
        }),
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels: Vec::new(),
        static_buttons: Vec::new(),
        static_fields,
        scroll_viewport,
        scroll_content_h: cy,
        scroll_y: clamped_scroll,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons,
        scroll_fields: Vec::new(),
        scroll_progress_bars: Vec::new(),
        scroll_swatches: Vec::new(),
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles: Vec::new(),
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
        font_preview_use_ui_font: false,
    }
}
