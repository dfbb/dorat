//! `TerminalPane` vertical settings category pane.

use std::time::Instant;

use dorat_core::config::{ConfigPatch, ConfirmCloseTabMode, CursorBlinkMode, CursorStyleConfig, NotificationPolicy, PowerSavingMode, TaskFamily};
use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::icons::UiIconId;
use dorat_core::power::PowerTier;

use crate::chrome::RectF;
use crate::modals::{is_modal_hovered, measure_checkbox_width_scaled, ModalAction, ModalButtonVisual, ModalLabelVisual, ModalSectionCard, push_labeled_field, SettingsFieldId, wrap_modal_text_with_advance};
use crate::session_view::{ViewEffects, WindowSessionView};
use crate::view_input::ConfigCommitPostAction;
use super::{PaneBuildContext, PaneBuildOutput, SettingsCategoryPane};

pub(super) struct TerminalPane;

impl SettingsCategoryPane for TerminalPane {
    fn build(&self, ctx: &PaneBuildContext<'_>) -> PaneBuildOutput {
        let PaneBuildContext {
            input, lang, ui, ui_char_w, content_w, pad, inner_w, row_h,
            card_header_h, label_h, sub_label_h, small_line_h, gap, fields,
            confirm_stop_server, ..
        } = *ctx;
        let mut scroll_cards = Vec::new();
        let mut scroll_labels = Vec::new();
        let mut scroll_buttons = Vec::new();
        let mut scroll_fields = Vec::new();
        let scroll_progress_bars = Vec::new();
        let mut cy = 0.0_f32;

            // Card 1: Shell & Buffer (with Confirm Before Closing Tab at bottom)
            let card_y = cy;
            cy += card_header_h;
            cy = push_labeled_field(
                &mut scroll_labels,
                &mut scroll_fields,
                pad,
                cy,
                inner_w,
                t(lang, StrKey::SettingsDefaultShellLabel),
                SettingsFieldId::Shell,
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
                t(lang, StrKey::SettingsScrollbackMbLabel),
                SettingsFieldId::ScrollbackMb,
                fields,
                input.hovered_target,
                false,
                lang,
                ui,
                ui_char_w,
            );
            cy += 8.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsConfirmCloseTabLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            let close_modes = [
                (
                    ConfirmCloseTabMode::Never,
                    t(lang, StrKey::SettingsConfirmCloseNever),
                ),
                (
                    ConfirmCloseTabMode::RunningProcess,
                    t(lang, StrKey::SettingsConfirmCloseRunning),
                ),
                (
                    ConfirmCloseTabMode::Always,
                    t(lang, StrKey::SettingsConfirmCloseAlways),
                ),
            ];
            let seg3_w = ((inner_w - gap * 2.0) / 3.0).max(0.0);
            for (i, (mode, label)) in close_modes.iter().enumerate() {
                let act = ModalAction::SetConfirmCloseTabMode(*mode);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg3_w + gap), cy, seg3_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.confirm_close_tab == *mode,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                title: Some(t(lang, StrKey::SettingsShellBufferCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 2: Cursor (style 4-way + blink 3-way)
            let cursor_card_y = cy;
            cy += card_header_h;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsCursorStyleLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            let cursor_styles = [
                (
                    CursorStyleConfig::Block,
                    t(lang, StrKey::SettingsCursorStyleBlock),
                ),
                (
                    CursorStyleConfig::Bar,
                    t(lang, StrKey::SettingsCursorStyleBar),
                ),
                (
                    CursorStyleConfig::Underline,
                    t(lang, StrKey::SettingsCursorStyleUnderline),
                ),
                (
                    CursorStyleConfig::Hollow,
                    t(lang, StrKey::SettingsCursorStyleHollow),
                ),
            ];
            let seg4_w = ((inner_w - gap * 3.0) / 4.0).max(0.0);
            for (i, (style, label)) in cursor_styles.iter().enumerate() {
                let act = ModalAction::SetCursorStyle(*style);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg4_w + gap), cy, seg4_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.cursor_style == *style,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + 8.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsCursorBlinkLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            let blink_modes = [
                (
                    CursorBlinkMode::Off,
                    t(lang, StrKey::SettingsCursorBlinkOff),
                ),
                (
                    CursorBlinkMode::Blink,
                    t(lang, StrKey::SettingsCursorBlinkClassic),
                ),
                (
                    CursorBlinkMode::Breathing,
                    t(lang, StrKey::SettingsCursorBlinkBreathing),
                ),
            ];
            for (i, (mode, label)) in blink_modes.iter().enumerate() {
                let act = ModalAction::SetCursorBlink(*mode);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg3_w + gap), cy, seg3_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.cursor_blink == *mode,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + pad;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, cursor_card_y, content_w, cy - cursor_card_y),
                title: Some(t(lang, StrKey::SettingsCursorCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 3: Scrolling & Power
            let perf_card_y = cy;
            cy += card_header_h;
            let smooth_lbl = t(lang, StrKey::SettingsSmoothScrollLabel);
            let smooth_w = measure_checkbox_width_scaled(smooth_lbl, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, smooth_w, row_h),
                label: smooth_lbl.to_string(),
                target: ModalAction::ToggleSmoothScroll,
                enabled: true,
                active: input.config.smooth_scroll,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::ToggleSmoothScroll),
                danger: false,
                ui_icon: None,
                checkbox: Some(input.config.smooth_scroll),
            });
            cy += row_h + 8.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsPowerSavingLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            let power_modes = [
                (
                    PowerSavingMode::Auto,
                    t(lang, StrKey::SettingsPowerSavingAuto),
                ),
                (
                    PowerSavingMode::Off,
                    t(lang, StrKey::SettingsPowerSavingOff),
                ),
                (
                    PowerSavingMode::Always,
                    t(lang, StrKey::SettingsPowerSavingAlways),
                ),
            ];
            for (i, (mode, label)) in power_modes.iter().enumerate() {
                let act = ModalAction::SetPowerSavingMode(*mode);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg3_w + gap), cy, seg3_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.power_saving_mode == *mode,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + 6.0;
            let tier_str = match input.power_tier {
                PowerTier::Full => t(lang, StrKey::PowerTierFull),
                PowerTier::Reduced => t(lang, StrKey::PowerTierReduced),
                PowerTier::Saver => t(lang, StrKey::PowerTierSaver),
            };
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: tf(lang, StrKey::SettingsPowerTierActive, &[("tier", tier_str)]),
                bold: false,
                muted: true,
                danger: false,
                scale: 0.82,
            });
            cy += label_h + pad - 4.0;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, perf_card_y, content_w, cy - perf_card_y),
                title: Some(t(lang, StrKey::SettingsPerformanceCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 4: Notifications (Agent policy + Task policy + Include prompt summary)
            let notify_card_y = cy;
            cy += card_header_h;
            let policy_opts = [
                (
                    NotificationPolicy::Off,
                    t(lang, StrKey::SettingsNotifyPolicyOff),
                ),
                (
                    NotificationPolicy::BlockedOnly,
                    t(lang, StrKey::SettingsNotifyPolicyBlockedOnly),
                ),
                (
                    NotificationPolicy::BlockedAndDone,
                    t(lang, StrKey::SettingsNotifyPolicyBlockedAndDone),
                ),
            ];
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsNotifyAgentPolicyLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            for (i, (pol, label)) in policy_opts.iter().enumerate() {
                let act = ModalAction::SetAgentNotificationPolicy(*pol);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg3_w + gap), cy, seg3_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.notifications.agent_policy == *pol,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + 8.0;
            scroll_labels.push(ModalLabelVisual {
                x: pad,
                y: cy,
                max_w: inner_w,
                text: t(lang, StrKey::SettingsNotifyTaskPolicyLabel).to_string(),
                bold: true,
                muted: false,
                danger: false,
                scale: 0.85,
            });
            cy += sub_label_h;
            for (i, (pol, label)) in policy_opts.iter().enumerate() {
                let act = ModalAction::SetTaskNotificationPolicy(*pol);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + (i as f32) * (seg3_w + gap), cy, seg3_w, row_h),
                    label: (*label).to_string(),
                    target: act.clone(),
                    enabled: true,
                    active: input.config.notifications.task_policy == *pol,
                    hovered: is_modal_hovered(input.hovered_target, &act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
            }
            cy += row_h + 6.0;
            let summary_lbl = t(lang, StrKey::SettingsNotifyIncludePromptSummary);
            let summary_w = measure_checkbox_width_scaled(summary_lbl, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, summary_w, row_h),
                label: summary_lbl.to_string(),
                target: ModalAction::ToggleIncludePromptSummary,
                enabled: true,
                active: input.config.notifications.include_prompt_summary,
                hovered: is_modal_hovered(
                    input.hovered_target,
                    &ModalAction::ToggleIncludePromptSummary,
                ),
                danger: false,
                ui_icon: None,
                checkbox: Some(input.config.notifications.include_prompt_summary),
            });
            cy += row_h + 4.0;
            for line in wrap_modal_text_with_advance(
                t(lang, StrKey::SettingsNotifyPolicyHint),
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
            cy += pad - 2.0;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, notify_card_y, content_w, cy - notify_card_y),
                title: Some(t(lang, StrKey::SettingsNotificationsCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 5: Task Detection (master toggle + 5 task family toggles when enabled)
            let task_card_y = cy;
            cy += card_header_h;
            let task_en_lbl = t(lang, StrKey::SettingsTaskDetectionEnabled);
            let task_en_w = measure_checkbox_width_scaled(task_en_lbl, inner_w, ui_char_w);
            scroll_buttons.push(ModalButtonVisual {
                rect: RectF::new(pad, cy, task_en_w, row_h),
                label: task_en_lbl.to_string(),
                target: ModalAction::ToggleTaskDetectionEnabled,
                enabled: true,
                active: input.config.tasks.enabled,
                hovered: is_modal_hovered(
                    input.hovered_target,
                    &ModalAction::ToggleTaskDetectionEnabled,
                ),
                danger: false,
                ui_icon: None,
                checkbox: Some(input.config.tasks.enabled),
            });
            cy += row_h + 6.0;
            if input.config.tasks.enabled {
                let families = [
                    (TaskFamily::Prompts, t(lang, StrKey::SettingsTaskFamilyPrompts)),
                    (TaskFamily::Tests, t(lang, StrKey::SettingsTaskFamilyTests)),
                    (TaskFamily::Builds, t(lang, StrKey::SettingsTaskFamilyBuilds)),
                    (TaskFamily::Infra, t(lang, StrKey::SettingsTaskFamilyInfra)),
                    (
                        TaskFamily::Transfers,
                        t(lang, StrKey::SettingsTaskFamilyTransfers),
                    ),
                ];
                let col_w = ((inner_w - gap) * 0.5).max(0.0);
                for (i, (fam, label)) in families.iter().enumerate() {
                    let col = i % 2;
                    let row = i / 2;
                    let fx = pad + (col as f32) * (col_w + gap);
                    let fy = cy + (row as f32) * (row_h + 4.0);
                    let enabled = input.config.tasks.is_family_enabled(*fam);
                    let act = ModalAction::ToggleTaskFamily(*fam);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(fx, fy, col_w, row_h),
                        label: (*label).to_string(),
                        target: act.clone(),
                        enabled: true,
                        active: enabled,
                        hovered: is_modal_hovered(input.hovered_target, &act),
                        danger: false,
                        ui_icon: None,
                        checkbox: Some(enabled),
                    });
                }
                let grid_rows = families.len().div_ceil(2) as f32;
                cy += grid_rows * (row_h + 4.0) + 2.0;
            }
            for line in wrap_modal_text_with_advance(
                t(lang, StrKey::SettingsTaskDetectionHint),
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
            cy += pad - 2.0;
            scroll_cards.push(ModalSectionCard {
                rect: RectF::new(0.0, task_card_y, content_w, cy - task_card_y),
                title: Some(t(lang, StrKey::SettingsTaskDetectionCardTitle).to_string()),
            });
            cy += 10.0;

            // Card 6: Server & Config (local server only)
            if !input.is_remote {
                let sys_card_y = cy;
                cy += card_header_h;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, inner_w, row_h),
                    label: t(lang, StrKey::ChromeOpenConfigToml).to_string(),
                    target: ModalAction::OpenConfigFile,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::OpenConfigFile),
                    danger: false,
                    ui_icon: Some(UiIconId::ExternalLink),
                    checkbox: None,
                });
                cy += row_h + gap;
                if confirm_stop_server {
                    let half_w = ((inner_w - gap) * 0.5).max(0.0);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, half_w, row_h),
                        label: t(lang, StrKey::ChromeConfirmStopAll).to_string(),
                        target: ModalAction::ConfirmStopServer,
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::ConfirmStopServer,
                        ),
                        danger: true,
                        ui_icon: None,
                        checkbox: None,
                    });
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad + half_w + gap, cy, half_w, row_h),
                        label: t(lang, StrKey::CommonCancel).to_string(),
                        target: ModalAction::CancelStopServer,
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::CancelStopServer,
                        ),
                        danger: false,
                        ui_icon: None,
                        checkbox: None,
                    });
                } else {
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, inner_w, row_h),
                        label: t(lang, StrKey::ChromeStopBackgroundServerQuit).to_string(),
                        target: ModalAction::RequestStopServer,
                        enabled: true,
                        active: false,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::RequestStopServer,
                        ),
                        danger: true,
                        ui_icon: None,
                        checkbox: None,
                    });
                }
                cy += row_h + pad;
                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, sys_card_y, content_w, cy - sys_card_y),
                    title: Some(t(lang, StrKey::SettingsServerConfigCardTitle).to_string()),
                });
            }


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
            ModalAction::SetAgentNotificationPolicy(policy) => {
                view.prepare_config_commit(
                    &[ConfigPatch::AgentNotificationPolicy(*policy)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::SetTaskNotificationPolicy(policy) => {
                view.prepare_config_commit(
                    &[ConfigPatch::TaskNotificationPolicy(*policy)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::ToggleIncludePromptSummary => {
                let next = !view.effective_config().notifications.include_prompt_summary;
                view.prepare_config_commit(
                    &[ConfigPatch::IncludePromptSummary(next)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::ToggleTaskDetectionEnabled => {
                let next = !view.effective_config().tasks.enabled;
                view.prepare_config_commit(
                    &[ConfigPatch::TaskDetectionEnabled(next)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::ToggleTaskFamily(family) => {
                let next = !view.effective_config().tasks.is_family_enabled(*family);
                view.prepare_config_commit(
                    &[ConfigPatch::TaskFamilyEnabled(*family, next)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::SetConfirmCloseTabMode(mode) => {
                view.prepare_config_commit(
                    &[ConfigPatch::ConfirmCloseTab(*mode)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::SetCursorStyle(style) => {
                view.prepare_config_commit(
                    &[ConfigPatch::CursorStyle(*style)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::SetCursorBlink(mode) => {
                view.prepare_config_commit(
                    &[ConfigPatch::CursorBlink(*mode)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::ToggleSmoothScroll => {
                let next = !view.local_config.smooth_scroll;
                view.prepare_config_commit(
                    &[ConfigPatch::SmoothScroll(next)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::SetPowerSavingMode(mode) => {
                view.prepare_config_commit(
                    &[ConfigPatch::PowerSavingMode(*mode)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            _ => false,
        }
    }
}
