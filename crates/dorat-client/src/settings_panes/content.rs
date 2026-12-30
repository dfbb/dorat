//! `ContentPane` vertical settings category pane.

use std::time::Instant;

use dorat_core::config::{ConfigPatch, UrlClickMode};
use dorat_core::i18n::{StrKey, t};

use crate::chrome::RectF;
use crate::modals::{ActiveModal, is_modal_hovered, ModalAction, ModalButtonVisual, ModalLabelVisual, ModalSectionCard, push_labeled_field, SettingsFieldId};
use crate::session_view::{ViewEffects, WindowSessionView};
use crate::view_input::ConfigCommitPostAction;
use super::{PaneBuildContext, PaneBuildOutput, SettingsCategoryPane};

pub(super) struct ContentPane;

impl SettingsCategoryPane for ContentPane {
    fn build(&self, ctx: &PaneBuildContext<'_>) -> PaneBuildOutput {
        let PaneBuildContext {
            input, lang, ui, ui_char_w, content_w, pad, inner_w, row_h,
            card_header_h, sub_label_h, gap, fields, ..
        } = *ctx;
        let mut scroll_cards = Vec::new();
        let mut scroll_labels = Vec::new();
        let mut scroll_buttons = Vec::new();
        let mut scroll_fields = Vec::new();
        let scroll_progress_bars = Vec::new();
        let mut cy = 0.0_f32;

            let card_y = cy;
            cy += card_header_h;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                t(lang, StrKey::SettingsContentSearchUrlLabel),
                SettingsFieldId::ContentSearchUrlTemplate,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 4.0;
            let presets = [
                ("Google", "https://www.google.com/search?q={query}"),
                ("Bing", "https://www.bing.com/search?q={query}"),
                ("DuckDuckGo", "https://duckduckgo.com/?q={query}"),
                ("GitHub", "https://github.com/search?q={query}"),
            ];
            let preset_h = (ui.btn_h - 4.0).max(22.0);
            let pw = ((inner_w - gap * 3.0) / 4.0).max(0.0);
            for (i, (name, tpl)) in presets.iter().enumerate() {
                let act = ModalAction::SetSearchTemplatePreset((*tpl).to_string());
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (pw + gap), cy, pw, preset_h),
                    label: (*name).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: fields.content_search_url_template.text.trim() == *tpl,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += preset_h + 8.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsContentUrlClickBehavior).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            let modes = [
                (
                    UrlClickMode::Smart,
                    t(lang, StrKey::SettingsContentUrlClickSmart),
                ),
                (
                    UrlClickMode::Direct,
                    t(lang, StrKey::SettingsContentUrlClickDirect),
                ),
                (
                    UrlClickMode::Modifier,
                    t(lang, StrKey::SettingsContentUrlClickModifier),
                ),
            ];
            let mw = ((inner_w - gap * 2.0) / 3.0).max(0.0);
            for (i, (mode, label)) in modes.iter().enumerate() {
                let act = ModalAction::SetUrlClickMode(*mode);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (mw + gap), cy, mw, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.content.url_click_mode == *mode,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some(t(lang, StrKey::SettingsContentCardTitle).to_string()),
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
        _now: Instant,
        eff: &mut ViewEffects,
    ) -> bool {
        match action {
            ModalAction::SetSearchTemplatePreset(tpl) => {
                if let Some(ActiveModal::Settings { fields, .. }) = view.overlays.open_modal_mut() {
                    fields.content_search_url_template.set_text(tpl);
                }
                view.prepare_config_commit(
                    &[ConfigPatch::SearchUrlTemplate(tpl.clone())],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::SetUrlClickMode(mode) => {
                view.prepare_config_commit(
                    &[ConfigPatch::UrlClickMode(*mode)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            _ => false,
        }
    }
}
