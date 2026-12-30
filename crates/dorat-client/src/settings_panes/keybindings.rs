//! `KeybindingsPane` vertical settings category pane.

use std::time::Instant;

use dorat_core::config::ConfigPatch;
use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::icons::UiIconId;
use dorat_core::keybindings::{KeyActionCategory, KeybindingsConfig};

use crate::chrome::RectF;
use crate::modals::{ActiveModal, is_modal_hovered, measure_button_width_scaled, ModalAction, ModalButtonVisual, ModalLabelVisual, ModalSectionCard};
use crate::session_view::{ViewEffects, WindowSessionView};
use crate::view_input::ConfigCommitPostAction;
use super::{PaneBuildContext, PaneBuildOutput, SettingsCategoryPane};

pub(super) struct KeybindingsPane;

impl SettingsCategoryPane for KeybindingsPane {
    fn build(&self, ctx: &PaneBuildContext<'_>) -> PaneBuildOutput {
        let PaneBuildContext {
            input, lang, ui, ui_char_w, content_w, pad, inner_w, row_h,
            card_header_h, sub_label_h, gap, recording_action, pending_conflict, ..
        } = *ctx;
        let mut scroll_cards = Vec::new();
        let mut scroll_labels = Vec::new();
        let mut scroll_buttons = Vec::new();
        let scroll_fields = Vec::new();
        let scroll_progress_bars = Vec::new();
        let mut cy = 0.0_f32;

            if let Some((target_act, conflict_act, binding)) = pending_conflict {
                let warn_y = cy;
                cy += 8.0;
                let shortcut_disp = binding.format_display(input.is_macos);
                let conflict_name = t(lang, conflict_act.str_key());
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: tf(
                        lang,
                        StrKey::SettingsKeybindingConflict,
                        &[("shortcut", &shortcut_disp), ("action", conflict_name)],
                    ),
                    bold: true,
                    muted: false,
                    danger: true,
                    scale: 0.85,
                });
                cy += sub_label_h;
                let half_w = ((inner_w - gap) * 0.5).max(0.0);
                let target_name = t(lang, target_act.str_key());
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, half_w, row_h),
                    label: tf(
                        lang,
                        StrKey::SettingsKeybindingReplaceFor,
                        &[("action", target_name)],
                    ),
                    target: ModalAction::ConfirmConflictReplace,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::ConfirmConflictReplace,
                    ),
                    danger: true,
                    ui_icon: None,
                    checkbox: None,
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + half_w + gap, cy, half_w, row_h),
                    label: t(lang, StrKey::CommonCancel).to_string(),
                    target: ModalAction::CancelConflict,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CancelConflict),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
                cy += row_h + 8.0;
                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, warn_y, content_w, cy - warn_y),
                    title: None,
                });
                cy += 8.0;
            }

            let reset_lbl = t(lang, StrKey::CommonReset);
            let reset_btn_w = measure_button_width_scaled(
                reset_lbl,
                false,
                50.0,
                (inner_w * 0.28).max(50.0),
                ui_char_w,
            );
            let bind_btn_w = (112.0 * ui.scale.max(1.0)).min(inner_w * 0.42);
            let label_w = (inner_w - bind_btn_w - reset_btn_w - gap * 2.0).max(40.0);

            for category in KeyActionCategory::ALL {
                let card_y = cy;
                cy += card_header_h;
                for &action in category.actions() {
                    let is_rec = recording_action == Some(action);
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy + ((row_h - ui.cell_h * 0.85) * 0.5).max(2.0),
                        max_w: label_w,
                        text: t(lang, action.str_key()).to_string(),
                        bold: is_rec,
                        muted: false,
                        danger: false,
                        scale: 0.85,
                    });
                    let bind_label = if is_rec {
                        t(lang, StrKey::SettingsKeybindingPressKeys).to_string()
                    } else {
                        input
                            .config
                            .keybindings
                            .get(action)
                            .map(|b| b.format_display(input.is_macos))
                            .unwrap_or_else(|| t(lang, StrKey::SettingsKeybindingUnbound).to_string())
                    };
                    let rec_target = if is_rec {
                        ModalAction::CancelRecordKeybinding
                    } else {
                        ModalAction::StartRecordKeybinding(action)
                    };
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad + label_w + gap, cy, bind_btn_w, row_h),
                        label: bind_label,
                        target: rec_target.clone(),
                        enabled: true,
                        active: is_rec,
                        hovered: is_modal_hovered(input.hovered_target, &rec_target),
                        danger: false,
                        ui_icon: None,
                        checkbox: None,
                    });
                    let rst_target = ModalAction::ResetKeybinding(action);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad + label_w + bind_btn_w + gap * 2.0, cy, reset_btn_w, row_h),
                        label: reset_lbl.to_string(),
                        target: rst_target.clone(),
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(input.hovered_target, &rst_target),
                        danger: false,
                        ui_icon: None,
                        checkbox: None,
                    });
                    cy += row_h + 4.0;
                }
                cy += pad - 4.0;
                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                    title: Some(t(lang, category.str_key()).to_string()),
                });
                cy += 8.0;
            }
            let reset_all_lbl = t(lang, StrKey::SettingsKeybindingResetAll);
            let reset_all_w =
                measure_button_width_scaled(reset_all_lbl, true, 180.0, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, reset_all_w, row_h),
                label: reset_all_lbl.to_string(),
                target: ModalAction::ResetAllKeybindings,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::ResetAllKeybindings),
                danger: true,
                ui_icon: Some(UiIconId::Keyboard),
                checkbox: None,
            });
            cy += row_h + pad;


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
            ModalAction::StartRecordKeybinding(act) => {
                if let Some(ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    fields,
                    ..
                }) = view.overlays.open_modal_mut()
                {
                    *recording_action = Some(*act);
                    *pending_conflict = None;
                    fields.focused = None;
                    view.mark_dirty();
                }
                true
            }
            ModalAction::CancelRecordKeybinding => {
                if let Some(ActiveModal::Settings {
                    recording_action, ..
                }) = view.overlays.open_modal_mut()
                {
                    *recording_action = None;
                    view.mark_dirty();
                }
                true
            }
            ModalAction::ResetKeybinding(act) => {
                let def = KeybindingsConfig::default_binding_for(*act, view.is_macos);
                if let Some(binding) = def
                    && let Some(conflict) =
                        view.local_config.keybindings.find_conflict(*act, binding)
                {
                    if let Some(ActiveModal::Settings {
                        recording_action,
                        pending_conflict,
                        ..
                    }) = view.overlays.open_modal_mut()
                    {
                        *recording_action = None;
                        *pending_conflict = Some((*act, conflict, binding));
                        view.mark_dirty();
                    }
                    return true;
                }
                if let Some(ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    ..
                }) = view.overlays.open_modal_mut()
                {
                    *recording_action = None;
                    *pending_conflict = None;
                }
                view.prepare_config_commit(
                    &[ConfigPatch::Keybinding(*act, def)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::ResetAllKeybindings => {
                if let Some(ActiveModal::Settings {
                    recording_action,
                    pending_conflict,
                    ..
                }) = view.overlays.open_modal_mut()
                {
                    *recording_action = None;
                    *pending_conflict = None;
                }
                view.prepare_config_commit(
                    &[ConfigPatch::ResetAllKeybindings],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::ConfirmConflictReplace => {
                let conflict = if let Some(ActiveModal::Settings {
                    pending_conflict, ..
                }) = view.overlays.open_modal_mut()
                {
                    pending_conflict.take()
                } else {
                    None
                };
                if let Some((target_act, conflict_act, binding)) = conflict {
                    view.prepare_config_commit(
                        &[
                            ConfigPatch::Keybinding(conflict_act, None),
                            ConfigPatch::Keybinding(target_act, Some(binding)),
                        ],
                        ConfigCommitPostAction::None,
                        eff,
                    );
                }
                true
            }
            ModalAction::CancelConflict => {
                if let Some(ActiveModal::Settings {
                    pending_conflict, ..
                }) = view.overlays.open_modal_mut()
                {
                    *pending_conflict = None;
                    view.mark_dirty();
                }
                true
            }
            _ => false,
        }
    }
}
