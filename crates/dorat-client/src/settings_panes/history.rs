//! `HistoryPane` vertical settings category pane.

use std::time::Instant;

use dorat_core::config::{ConfigPatch, MAX_HISTORY_SCREEN_MAX_LINES, MAX_HISTORY_SHELL_MAX_ENTRIES};
use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::icons::UiIconId;
use dorat_core::protocol::{ClientControl, WireFrame};

use crate::chrome::RectF;
use crate::modals::{ActiveModal, is_modal_hovered, measure_button_width_scaled, ModalAction, ModalButtonVisual, ModalLabelVisual, ModalSectionCard, push_labeled_field, SettingsFieldId, wrap_modal_text_with_advance};
use crate::session_view::{ViewEffects, WindowSessionView};
use crate::view_input::ConfigCommitPostAction;
use super::{PaneBuildContext, PaneBuildOutput, SettingsCategoryPane};

pub(super) struct HistoryPane;

impl SettingsCategoryPane for HistoryPane {
    fn build(&self, ctx: &PaneBuildContext<'_>) -> PaneBuildOutput {
        let PaneBuildContext {
            input, lang, ui, ui_char_w, content_w, pad, inner_w, row_h,
            card_header_h, label_h, sub_label_h, small_line_h, gap, fields,
            confirm_clear_history, ..
        } = *ctx;
        let mut scroll_cards = Vec::new();
        let mut scroll_labels = Vec::new();
        let mut scroll_buttons = Vec::new();
        let mut scroll_fields = Vec::new();
        let scroll_progress_bars = Vec::new();
        let mut cy = 0.0_f32;

            let card_y = cy;
            cy += card_header_h;
            let toggle = ModalAction::ToggleHistoryEnabled;
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w, row_h),
                label: if input.config.history.enabled {
                    t(lang, StrKey::SettingsHistoryPersistenceOn).to_string()
                } else {
                    t(lang, StrKey::SettingsHistoryPersistenceOff).to_string()
                },
                target: toggle.clone(),
                enabled: true,
                active: input.config.history.enabled,
                hovered: is_modal_hovered(input.hovered_target, &toggle),
                danger: false,
                ui_icon: Some(UiIconId::History),
                checkbox: None,
            });
            cy += row_h + gap;
            let encrypt_toggle = ModalAction::ToggleHistoryEncryptScrollback;
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, inner_w, row_h),
                label: if input.config.history.encrypt_scrollback {
                    t(lang, StrKey::SettingsHistoryEncryptOn).to_string()
                } else {
                    t(lang, StrKey::SettingsHistoryEncryptOff).to_string()
                },
                target: encrypt_toggle.clone(),
                enabled: true,
                active: input.config.history.encrypt_scrollback,
                hovered: is_modal_hovered(input.hovered_target, &encrypt_toggle),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            cy += row_h + 4.0;
            for line in wrap_modal_text_with_advance(
                t(lang, StrKey::SettingsHistoryEncryptHint),
                inner_w,
                0.80,
                ui_char_w,
            ) {
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: line,
                    bold: false,
                    muted: true,
                    danger: false,
                    scale: 0.80,
                });
                cy += small_line_h;
            }
            if input.history_encryption_paused {
                cy += 2.0;
                for line in wrap_modal_text_with_advance(
                    t(lang, StrKey::SettingsHistoryEncryptPausedWarning),
                    inner_w,
                    0.82,
                    ui_char_w,
                ) {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: inner_w,
                        text: line,
                        bold: true,
                        muted: false,
                        danger: true,
                        scale: 0.82,
                    });
                    cy += small_line_h;
                }
            }
            cy += 4.0;
            let max_screen = MAX_HISTORY_SCREEN_MAX_LINES.to_string();
            let screen_lbl = tf(
                lang,
                StrKey::SettingsHistoryScreenMaxLinesLabel,
                &[("max", &max_screen)],
            );
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                &screen_lbl,
                SettingsFieldId::HistoryScreenMaxLines,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 4.0;
            let max_shell = MAX_HISTORY_SHELL_MAX_ENTRIES.to_string();
            let shell_lbl = tf(
                lang,
                StrKey::SettingsHistoryShellMaxEntriesLabel,
                &[("max", &max_shell)],
            );
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                &shell_lbl,
                SettingsFieldId::HistoryShellMaxEntries,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 6.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: tf(
                    lang,
                    StrKey::SettingsHistoryDirectory,
                    &[("dir", input.history_dir_display)],
                ),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.82,
            });
            cy += label_h;

            if confirm_clear_history {
                let half_w = ((inner_w - gap) * 0.5).max(0.0);
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: t(lang, StrKey::SettingsHistoryConfirmClearPrompt).to_string(),
                    bold: false,
                    muted: false,
                    danger: true,
                    scale: 0.84,
                });
                cy += sub_label_h;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, half_w, row_h),
                    label: t(lang, StrKey::SettingsHistoryConfirmClear).to_string(),
                    target: ModalAction::ConfirmClearHistoryCache,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::ConfirmClearHistoryCache,
                    ),
                    danger: true,
                    ui_icon: Some(UiIconId::Trash),
                    checkbox: None,
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + half_w + gap, cy, half_w, row_h),
                    label: t(lang, StrKey::CommonCancel).to_string(),
                    target: ModalAction::CancelClearHistoryCache,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::CancelClearHistoryCache,
                    ),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            } else {
                let clear_lbl = t(lang, StrKey::SettingsHistoryClearCache);
                let clear_w =
                    measure_button_width_scaled(clear_lbl, true, 180.0, inner_w, ui_char_w);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, clear_w, row_h),
                    label: clear_lbl.to_string(),
                    target: ModalAction::RequestClearHistoryCache,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::RequestClearHistoryCache,
                    ),
                    danger: true,
                    ui_icon: Some(UiIconId::Trash),
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some(t(lang, StrKey::SettingsHistoryCardTitle).to_string()),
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
            ModalAction::ToggleHistoryEnabled => {
                let next = !view.effective_config().history.enabled;
                view.prepare_config_commit(
                    &[ConfigPatch::HistoryEnabled(next)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::ToggleHistoryEncryptScrollback => {
                let next = !view.effective_config().history.encrypt_scrollback;
                view.prepare_config_commit(
                    &[ConfigPatch::HistoryEncryptScrollback(next)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::RequestClearHistoryCache => {
                if let Some(ActiveModal::Settings {
                    confirm_clear_history,
                    ..
                }) = view.overlays.open_modal_mut()
                {
                    *confirm_clear_history = true;
                    view.mark_dirty();
                }
                true
            }
            ModalAction::ConfirmClearHistoryCache => {
                let lang = view.resolved_language();
                if let Some(ActiveModal::Settings {
                    confirm_clear_history,
                    save_feedback,
                    ..
                }) = view.overlays.open_modal_mut()
                {
                    *confirm_clear_history = false;
                    *save_feedback =
                        Some(t(lang, StrKey::RuntimeHistoryClearRequested).to_string());
                }
                if let Ok(f) = WireFrame::client_control(&ClientControl::ClearHistoryCache) {
                    eff.outbound.push(f);
                }
                view.mark_dirty();
                true
            }
            ModalAction::CancelClearHistoryCache => {
                if let Some(ActiveModal::Settings {
                    confirm_clear_history,
                    ..
                }) = view.overlays.open_modal_mut()
                {
                    *confirm_clear_history = false;
                    view.mark_dirty();
                }
                true
            }
            _ => false,
        }
    }
}
