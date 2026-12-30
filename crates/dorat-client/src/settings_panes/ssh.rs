//! `SshPane` vertical settings category pane.

use std::time::Instant;

use dorat_core::config::ConfigPatch;
use dorat_core::i18n::{StrKey, t};
use dorat_core::icons::UiIconId;

use crate::chrome::RectF;
use crate::modals::{ActiveModal, is_modal_hovered, measure_button_width_scaled, ModalAction, ModalButtonVisual, ModalLabelVisual, ModalSectionCard, push_labeled_field, SettingsFieldId, wrap_modal_text_with_advance};
use crate::session_view::{ViewEffects, WindowSessionView};
use crate::view_input::ConfigCommitPostAction;
use super::{PaneBuildContext, PaneBuildOutput, SettingsCategoryPane};

pub(super) struct SshPane;

impl SettingsCategoryPane for SshPane {
    fn build(&self, ctx: &PaneBuildContext<'_>) -> PaneBuildOutput {
        let PaneBuildContext {
            input, lang, ui, ui_char_w, content_w, pad, inner_w, row_h,
            card_header_h, label_h, small_line_h, gap, fields, ..
        } = *ctx;
        let mut scroll_cards = Vec::new();
        let mut scroll_labels = Vec::new();
        let mut scroll_buttons = Vec::new();
        let mut scroll_fields = Vec::new();
        let scroll_progress_bars = Vec::new();
        let mut cy = 0.0_f32;

            // Card 1: Add / Edit SSH Host form
            let form_card_y = cy;
            cy += card_header_h;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                t(lang, StrKey::SettingsSshTitleLabel),
                SettingsFieldId::SshHostTitle,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 6.0;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                t(lang, StrKey::SettingsSshCommandLabel),
                SettingsFieldId::SshHostCommand,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 8.0;
            let is_editing = fields.editing_ssh_index.is_some();
            let submit_lbl = if is_editing {
                t(lang, StrKey::SettingsSshSaveButton)
            } else {
                t(lang, StrKey::SettingsSshAddButton)
            };
            let submit_w =
                measure_button_width_scaled(submit_lbl, false, 96.0, inner_w * 0.5, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, submit_w, row_h),
                label: submit_lbl.to_string(),
                target: ModalAction::SaveSshHost,
                enabled: true,
                active: true,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::SaveSshHost),
                danger: false,
                ui_icon: None,
                checkbox: None,
            });
            if is_editing {
                let cancel_lbl = t(lang, StrKey::SettingsSshCancelButton);
                let cancel_w = measure_button_width_scaled(
                    cancel_lbl,
                    false,
                    80.0,
                    (inner_w - submit_w - gap).max(0.0),
                    ui_char_w,
                );
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + submit_w + gap, cy, cancel_w, row_h),
                    label: cancel_lbl.to_string(),
                    target: ModalAction::CancelEditSshHost,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::CancelEditSshHost,
                    ),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, form_card_y, content_w, cy - form_card_y),
                title: Some(
                    if is_editing {
                        t(lang, StrKey::SettingsSshEditCardTitle)
                    } else {
                        t(lang, StrKey::SettingsSshAddCardTitle)
                    }
                    .to_string(),
                ),
            });
            cy += 10.0;

            // Card 2: Configured SSH Hosts list
            let list_card_y = cy;
            cy += card_header_h;
            if input.config.ssh_hosts.is_empty() {
                for line in wrap_modal_text_with_advance(
                    t(lang, StrKey::SettingsSshEmptyListHint),
                    inner_w,
                    0.82,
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
                        scale: 0.82,
                    });
                    cy += small_line_h;
                }
                cy += pad - 2.0;
            } else {
                let icon_btn_w = (row_h * 1.05).clamp(26.0, 44.0);
                let text_w = (inner_w - icon_btn_w * 2.0 - gap * 2.0).max(40.0);
                let item_h = (label_h + small_line_h).max(row_h + 4.0);
                for (idx, host) in input.config.ssh_hosts.iter().enumerate() {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: text_w,
                        text: host.title.clone(),
                        bold: true,
                        muted: false,
                        danger: false,
                        scale: 0.88,
                    });
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy + label_h - 2.0,
                        max_w: text_w,
                        text: host.command.clone(),
                        bold: false,
                        muted: true,
                        danger: false,
                        scale: 0.78,
                    });
                    let btn_y = cy + ((item_h - row_h) * 0.5).max(0.0);
                    let edit_act = ModalAction::EditSshHost(idx);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad + text_w + gap, btn_y, icon_btn_w, row_h),
                        label: String::new(),
                        target: edit_act.clone(),
                        enabled: true,
                        active: fields.editing_ssh_index == Some(idx),
                        hovered: is_modal_hovered(input.hovered_target, &edit_act),
                        danger: false,
                        ui_icon: Some(UiIconId::Rename),
                        checkbox: None,
                    });
                    let del_act = ModalAction::DeleteSshHost(idx);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(
                            pad + text_w + icon_btn_w + gap * 2.0,
                            btn_y,
                            icon_btn_w,
                            row_h,
                        ),
                        label: String::new(),
                        target: del_act.clone(),
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(input.hovered_target, &del_act),
                        danger: true,
                        ui_icon: Some(UiIconId::Trash),
                        checkbox: None,
                    });
                    cy += item_h + gap;
                }
                cy += pad - gap;
            }
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, list_card_y, content_w, cy - list_card_y),
                title: Some(t(lang, StrKey::SettingsSshListCardTitle).to_string()),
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
            ModalAction::SaveSshHost => {
                view.save_ssh_host_from_modal(eff);
                true
            }
            ModalAction::CancelEditSshHost => {
                let lang = view.resolved_language();
                if let Some(ActiveModal::Settings {
                    fields,
                    save_feedback,
                    ..
                }) = view.overlays.open_modal_mut()
                {
                    fields.reset_ssh_form(lang);
                    *save_feedback = None;
                    view.mark_dirty();
                }
                true
            }
            ModalAction::EditSshHost(idx) => {
                if let Some(host) = view.effective_ssh_hosts().get(*idx).cloned()
                    && let Some(ActiveModal::Settings {
                        fields,
                        scroll_y,
                        save_feedback,
                        ..
                    }) = view.overlays.open_modal_mut()
                {
                    fields.ssh_host_title.set_text(&host.title);
                    fields.ssh_host_title.set_error(None);
                    fields.ssh_host_command.set_text(&host.command);
                    fields.ssh_host_command.set_error(None);
                    fields.editing_ssh_index = Some(*idx);
                    fields.focused = Some(SettingsFieldId::SshHostTitle);
                    *scroll_y = 0.0;
                    *save_feedback = None;
                    view.mark_dirty();
                }
                true
            }
            ModalAction::DeleteSshHost(idx) => {
                let current_hosts = view.effective_ssh_hosts();
                if *idx < current_hosts.len() {
                    let mut next_hosts = current_hosts.to_vec();
                    next_hosts.remove(*idx);
                    view.prepare_config_commit(
                        &[ConfigPatch::SshHosts(next_hosts)],
                        ConfigCommitPostAction::AdjustSshEditIndexAfterDelete {
                            deleted_idx: *idx,
                            notice: StrKey::SettingsSshDeletedNotice,
                        },
                        eff,
                    );
                }
                true
            }
            _ => false,
        }
    }
}
