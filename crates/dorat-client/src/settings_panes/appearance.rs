//! `AppearancePane` vertical settings category pane.

use std::time::Instant;

use dorat_core::config::{ConfigPatch, MAX_FONT_SIZE, MAX_OPACITY, MAX_UI_FONT_SIZE, MIN_FONT_SIZE, MIN_OPACITY, MIN_UI_FONT_SIZE};
use dorat_core::i18n::{Language, LanguagePreference, StrKey, t, tf};
use dorat_core::icons::UiIconId;

use crate::chrome::RectF;
use crate::modals::{is_modal_hovered, measure_button_width_scaled, MinimumContrastPreset, ModalAction, ModalButtonVisual, ModalLabelVisual, ModalSectionCard};
use crate::runtime::ClientAction;
use crate::session_view::{ViewEffects, WindowSessionView};
use crate::view_input::{ConfigCommitPostAction, WindowCommand};
use super::{PaneBuildContext, PaneBuildOutput, SettingsCategoryPane};

pub(super) struct AppearancePane;

impl SettingsCategoryPane for AppearancePane {
    fn build(&self, ctx: &PaneBuildContext<'_>) -> PaneBuildOutput {
        let PaneBuildContext {
            input, lang, ui, ui_char_w, content_w, pad, inner_w, row_h,
            card_header_h, label_h, sub_label_h, gap, ..
        } = *ctx;
        let mut scroll_cards = Vec::new();
        let mut scroll_labels = Vec::new();
        let mut scroll_buttons = Vec::new();
        let scroll_fields = Vec::new();
        let scroll_progress_bars = Vec::new();
        let mut cy = 0.0_f32;

            // Card 0: Language (Auto (System) + all 9 languages in native autonyms)
            let lang_card_y = cy;
            cy += card_header_h;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsLanguageHint).to_string(),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.82,
            });
            cy += sub_label_h;
            let lang_btn_h = (ui.btn_h - 2.0).max(24.0);
            let auto_act = ModalAction::SetLanguage(LanguagePreference::Auto);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w, lang_btn_h),
                label: t(lang, StrKey::SettingsLanguageAuto).to_string(),
                target: auto_act.clone(),
                enabled: true,
                active: input.config.language == LanguagePreference::Auto,
                hovered: is_modal_hovered(input.hovered_target, &auto_act),
                danger: false,
                ui_icon: Some(UiIconId::Globe),
                checkbox: None,
            });
            cy += lang_btn_h + gap;

            let lang_cols: usize = if inner_w >= (280.0 * ui.scale.max(1.0)).min(480.0) {
                3
            } else {
                2
            };
            let lang_btn_w =
                ((inner_w - gap * (lang_cols as f32 - 1.0)) / lang_cols as f32).max(0.0);
            for (idx, option_lang) in Language::ALL.iter().enumerate() {
                let col_i = idx % lang_cols;
                let row_i = idx / lang_cols;
                let bx = pad + (col_i as f32) * (lang_btn_w + gap);
                let by = cy + (row_i as f32) * (lang_btn_h + gap);
                let pref = LanguagePreference::Fixed(*option_lang);
                let act = ModalAction::SetLanguage(pref);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(bx, by, lang_btn_w, lang_btn_h),
                    label: option_lang.native_name().to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.language == pref,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            let lang_rows = Language::ALL.len().div_ceil(lang_cols);
            cy += (lang_rows as f32) * lang_btn_h
                + (lang_rows.saturating_sub(1) as f32) * gap
                + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, lang_card_y, content_w, cy - lang_card_y),
                title: Some(t(lang, StrKey::SettingsLanguageCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 1: Theme
            let card_y = cy;
            cy += card_header_h;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: tf(
                    lang,
                    StrKey::SettingsActiveTheme,
                    &[
                        ("name", input.resolved_theme_name),
                        ("spec", &input.config.theme),
                    ],
                ),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.85,
            });
            cy += label_h;
            let theme_btn = ModalAction::OpenThemeBrowser;
            let browse_themes_lbl = t(lang, StrKey::SettingsBrowseThemes);
            let browse_themes_w =
                measure_button_width_scaled(browse_themes_lbl, true, 160.0, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, browse_themes_w, row_h),
                label: browse_themes_lbl.to_string(),
                target: theme_btn.clone(),
                enabled: true,
                active: true,
                hovered: is_modal_hovered(input.hovered_target, &theme_btn),
                danger: false,
                ui_icon: Some(UiIconId::Theme),
                checkbox: None,
            });
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some(t(lang, StrKey::SettingsThemeCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 2: Font & Opacity
            let card2_y = cy;
            cy += card_header_h;
            let size_str = format!("{:.0}", input.config.font_size);
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: tf(
                    lang,
                    StrKey::SettingsFontSummary,
                    &[("family", &input.config.font_family), ("size", &size_str)],
                ),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.85,
            });
            cy += label_h;
            let font_btn = ModalAction::OpenFontBrowser;
            let browse_fonts_lbl = t(lang, StrKey::SettingsBrowseFonts);
            let browse_fonts_w =
                measure_button_width_scaled(browse_fonts_lbl, true, 160.0, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, browse_fonts_w, row_h),
                label: browse_fonts_lbl.to_string(),
                target: font_btn.clone(),
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &font_btn),
                danger: false,
                ui_icon: Some(UiIconId::Font),
                checkbox: None,
            });
            cy += row_h + gap;

            // Terminal font size stepper
            let step_w = (34.0 * ui.scale.max(1.0)).clamp(34.0, (inner_w * 0.25).max(34.0));
            let mid_w = (inner_w - step_w * 2.0 - gap * 2.0).max(40.0);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, step_w, row_h),
                label: "A-".to_string(),
                target: ModalAction::FontSizeDecrease,
                enabled: input.config.font_size > MIN_FONT_SIZE,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontSizeDecrease),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + gap, cy, mid_w, row_h),
                label: tf(lang, StrKey::SettingsFontSizeReset, &[("size", &size_str)]),
                target: ModalAction::FontSizeReset,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontSizeReset),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + mid_w + gap * 2.0, cy, step_w, row_h),
                label: "A+".to_string(),
                target: ModalAction::FontSizeIncrease,
                enabled: input.config.font_size < MAX_FONT_SIZE,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::FontSizeIncrease),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            cy += row_h + gap + 4.0;

            // Independent UI Font & UI Font Size (10..=32pt)
            let ui_size_str = format!("{:.0}", input.config.ui_font_size);
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: tf(
                    lang,
                    StrKey::SettingsUiFontSummary,
                    &[
                        ("family", &input.config.ui_font_family),
                        ("size", &ui_size_str),
                    ],
                ),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.85,
            });
            cy += label_h;
            let ui_font_btn = ModalAction::OpenUiFontBrowser;
            let browse_ui_fonts_lbl = t(lang, StrKey::SettingsBrowseUiFonts);
            let browse_ui_fonts_w =
                measure_button_width_scaled(browse_ui_fonts_lbl, true, 160.0, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, browse_ui_fonts_w, row_h),
                label: browse_ui_fonts_lbl.to_string(),
                target: ui_font_btn.clone(),
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ui_font_btn),
                danger: false,
                ui_icon: Some(UiIconId::Font),
                checkbox: None,
            });
            cy += row_h + gap;

            // UI font size stepper [A-] [UI Size: {size}pt (Reset)] [A+]
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, step_w, row_h),
                label: "A-".to_string(),
                target: ModalAction::UiFontSizeDecrease,
                enabled: input.config.ui_font_size > MIN_UI_FONT_SIZE,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::UiFontSizeDecrease),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + gap, cy, mid_w, row_h),
                label: tf(
                    lang,
                    StrKey::SettingsUiFontSizeReset,
                    &[("size", &ui_size_str)],
                ),
                target: ModalAction::UiFontSizeReset,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::UiFontSizeReset),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + mid_w + gap * 2.0, cy, step_w, row_h),
                label: "A+".to_string(),
                target: ModalAction::UiFontSizeIncrease,
                enabled: input.config.ui_font_size < MAX_UI_FONT_SIZE,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::UiFontSizeIncrease),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            cy += row_h + gap + 4.0;

            // Opacity stepper
            let opacity_pct = ((input.config.opacity * 100.0).round() as u32).to_string();
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, step_w, row_h),
                label: "-".to_string(),
                target: ModalAction::OpacityDecrease,
                enabled: input.config.opacity > MIN_OPACITY + 0.001,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::OpacityDecrease),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            scroll_labels.push(ModalLabelVisual {
                x: pad + step_w + gap + 6.0,
                y: cy + ((row_h - ui.cell_h * 0.9) * 0.5).max(2.0),
                max_w: (mid_w - 12.0).max(0.0),
                text: tf(lang, StrKey::ChromeOpacityLabel, &[("pct", &opacity_pct)]),
                bold: false,
                muted: false,
                danger: false,
                scale: 0.9,
            });
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad + step_w + mid_w + gap * 2.0, cy, step_w, row_h),
                label: "+".to_string(),
                target: ModalAction::OpacityIncrease,
                enabled: input.config.opacity < MAX_OPACITY - 0.001,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::OpacityIncrease),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            cy += row_h + gap;

            // Minimum contrast label + 3 equal-width preset buttons (1.0 / 1.1 / 3.0)
            let min_contrast_str = format!("{:.1}", input.config.minimum_contrast);
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy + 2.0,
                max_w: inner_w,
                text: tf(
                    lang,
                    StrKey::SettingsMinimumContrastLabel,
                    &[("value", &min_contrast_str)],
                ),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.85,
            });
            cy += label_h;

            let mc_btn_w = ((inner_w - gap * 2.0) / 3.0).max(0.0);
            for (idx, preset) in MinimumContrastPreset::ALL.iter().copied().enumerate() {
                let target = ModalAction::SetMinimumContrast(preset);
                let bx = pad + (idx as f32) * (mc_btn_w + gap);
                let is_active = (input.config.minimum_contrast - preset.value()).abs() < 0.01;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(bx, cy, mc_btn_w, row_h),
                    label: preset.label().to_string(),
                    target: target.clone(),
                    enabled: true,
                    active: is_active,
                    hovered: is_modal_hovered(input.hovered_target, &target),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card2_y, content_w, cy - card2_y),
                title: Some(t(lang, StrKey::SettingsFontWindowCardTitle).to_string()),
            });


        PaneBuildOutput {
            content_h: cy.max(0.0),
            cards: scroll_cards,
            labels: scroll_labels,
            buttons: scroll_buttons,
            fields: scroll_fields,
            progress_bars: scroll_progress_bars,
        }
    }

    fn handle_action(
        &self,
        view: &mut WindowSessionView,
        action: &ModalAction,
        now: Instant,
        eff: &mut ViewEffects,
    ) -> bool {
        match action {
            ModalAction::OpenThemeBrowser => {
                eff.merge(view.open_theme_browser());
                true
            }
            ModalAction::OpenFontBrowser => {
                eff.merge(view.open_font_browser());
                eff.actions.push(ClientAction::RequestFontList);
                true
            }
            ModalAction::OpenUiFontBrowser => {
                let need_list = view.available_all_fonts.is_empty();
                eff.merge(view.open_ui_font_browser());
                if need_list {
                    eff.actions.push(ClientAction::RequestAllFontList);
                }
                true
            }
            ModalAction::SetLanguage(pref) => {
                view.prepare_config_commit(
                    &[ConfigPatch::Language(*pref)],
                    ConfigCommitPostAction::LanguageChanged,
                    eff,
                );
                true
            }
            ModalAction::FontSizeDecrease => {
                eff.merge(view.execute_at(WindowCommand::FontSizeDecrease, now));
                true
            }
            ModalAction::FontSizeIncrease => {
                eff.merge(view.execute_at(WindowCommand::FontSizeIncrease, now));
                true
            }
            ModalAction::FontSizeReset => {
                eff.merge(view.execute_at(WindowCommand::FontSizeReset, now));
                true
            }
            ModalAction::UiFontSizeDecrease => {
                eff.merge(view.execute_at(WindowCommand::UiFontSizeDecrease, now));
                true
            }
            ModalAction::UiFontSizeIncrease => {
                eff.merge(view.execute_at(WindowCommand::UiFontSizeIncrease, now));
                true
            }
            ModalAction::UiFontSizeReset => {
                eff.merge(view.execute_at(WindowCommand::UiFontSizeReset, now));
                true
            }
            ModalAction::OpacityDecrease => {
                eff.merge(view.execute_at(WindowCommand::OpacityDecrease, now));
                true
            }
            ModalAction::OpacityIncrease => {
                eff.merge(view.execute_at(WindowCommand::OpacityIncrease, now));
                true
            }
            ModalAction::SetMinimumContrast(preset) => {
                view.prepare_config_commit(
                    &[ConfigPatch::MinimumContrast(preset.value())],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            _ => false,
        }
    }
}
