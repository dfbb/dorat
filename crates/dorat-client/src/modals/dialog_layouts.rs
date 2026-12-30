use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::icons::UiIconId;
use dorat_core::workspace::{CloseTabGuardInfo, TabAgentStatus};

use crate::chrome::{HitTarget, RectF};
use crate::render_scene::UiFontMetrics;
use crate::text_field::TextFieldState;

use super::{
    ModalAction, ModalButtonVisual, ModalLabelVisual, ModalLayout, ModalLayoutInput,
    ModalTextFieldVisual, clamp_modal_rect, is_modal_hovered, measure_button_width_scaled,
    wrap_modal_text_with_advance,
};

pub(super) fn build_workspace_rename_modal(
    input: &ModalLayoutInput<'_>,
    field: &TextFieldState,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let header_h = ui.header_h;
    let line_h = ui.label_row_h;
    let field_h = ui.row_h;
    let btn_h = ui.row_h;
    let pad = 12.0_f32;
    let desired_w = (400.0 * ui.scale.clamp(1.0, 1.45)).max(400.0);
    let est_modal_w = clamp_modal_rect(desired_w, 200.0, input.win_w, input.win_h).w;
    let est_inner_w = (est_modal_w - pad * 2.0).max(40.0);
    let prompt_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::ModalRenameWorkspacePrompt),
        est_inner_w,
        0.85,
        ui_char_w,
    );
    let prompt_block_h = (prompt_lines.len().max(1) as f32) * line_h;
    let desired_h =
        (header_h + 6.0 + prompt_block_h + 4.0 + field_h + 16.0 + btn_h + 12.0).max(168.0);
    let modal_rect = clamp_modal_rect(desired_w, desired_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let prompt_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::ModalRenameWorkspacePrompt),
        inner_w,
        0.85,
        ui_char_w,
    );

    let prompt_y = modal_rect.y + header_h + 4.0;
    let mut static_labels = Vec::with_capacity(prompt_lines.len());
    for (idx, line) in prompt_lines.iter().enumerate() {
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y: prompt_y + (idx as f32) * line_h,
            max_w: inner_w,
            text: line.clone(),
            bold: false,
            muted: true,
            danger: false,
            scale: 0.85,
        });
    }
    let field_y = prompt_y + (prompt_lines.len().max(1) as f32) * line_h + 4.0;
    let static_fields = vec![ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, field_y, inner_w, field_h),
        field: field.clone(),
        focused: true,
        target: ModalAction::WorkspaceRenameFocusField,
        reveal_button: None,
    }];

    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let save_lbl = t(lang, StrKey::CommonSave);
    let max_each = ((inner_w - 8.0) * 0.5).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 84.0, max_each, ui_char_w);
    let save_w = measure_button_width_scaled(save_lbl, false, 84.0, max_each, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(field_y + field_h + 6.0);
    let static_buttons = vec![
        ModalButtonVisual {
            rect: RectF::new(
                modal_rect.right() - save_w - cancel_w - 20.0,
                btn_y,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::WorkspaceRenameCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceRenameCancel),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - save_w - 12.0, btn_y, save_w, btn_h),
            label: save_lbl.to_string(),
            target: ModalAction::WorkspaceRenameConfirm,
            enabled: true,
            active: true,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::WorkspaceRenameConfirm),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: true,
        modal_rect,
        title: t(lang, StrKey::ModalRenameWorkspaceTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels,
        static_buttons,
        static_fields,
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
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

pub(super) fn build_confirm_delete_workspace_modal(
    input: &ModalLayoutInput<'_>,
    workspace_id: &str,
    workspace_name: &str,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (400.0 * ui.scale.clamp(1.0, 1.45)).max(400.0);
    let pad = 12.0_f32;
    let scale = 0.9_f32;
    let line_h = ui_line_h.max(20.0);
    let btn_h = ui.row_h;
    let header_off = ui.header_h + 10.0;

    let preview_w = clamp_modal_rect(desired_w, 156.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let message = tf(
        lang,
        StrKey::ModalDeleteWorkspacePrompt,
        &[("name", workspace_name)],
    );
    let wrapped = wrap_modal_text_with_advance(&message, preview_inner_w, scale, ui_char_w);
    let needed_h =
        (header_off + (wrapped.len().max(1) as f32) * line_h + 16.0 + btn_h + 12.0).max(156.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let delete_lbl = t(lang, StrKey::CommonDelete);
    let max_each = ((inner_w - 8.0) * 0.5).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 88.0, max_each, ui_char_w);
    let delete_w = measure_button_width_scaled(delete_lbl, true, 96.0, max_each, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + header_off + line_h);

    let mut static_labels = Vec::with_capacity(wrapped.len());
    for (idx, line) in wrapped.into_iter().enumerate() {
        let y = modal_rect.y + header_off + (idx as f32) * line_h;
        if idx > 0 && y + line_h * 0.75 > btn_y - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: false,
            scale,
        });
    }

    let confirm_act = ModalAction::DeleteWorkspaceConfirm(workspace_id.to_string());
    let static_buttons = vec![
        ModalButtonVisual {
            rect: RectF::new(
                modal_rect.right() - delete_w - cancel_w - 20.0,
                btn_y,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::DeleteWorkspaceCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::DeleteWorkspaceCancel),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - delete_w - 12.0, btn_y, delete_w, btn_h),
            label: delete_lbl.to_string(),
            target: confirm_act.clone(),
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &confirm_act),
            danger: true,
            ui_icon: Some(UiIconId::Trash),
            checkbox: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalDeleteWorkspaceTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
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

pub(super) fn build_confirm_close_tab_modal(
    input: &ModalLayoutInput<'_>,
    tab_id: &str,
    tab_title: &str,
    guard: &CloseTabGuardInfo,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (460.0 * ui.scale.clamp(1.0, 1.45)).max(460.0);
    let pad = 12.0_f32;
    let prompt_scale = 0.9_f32;
    let detail_scale = 0.84_f32;
    let prompt_lh = ui_line_h.max(20.0);
    let detail_lh = ui.sub_label_h.max(18.0);
    let btn_h = ui.row_h;
    let header_off = ui.header_h + 10.0;

    let preview_w = clamp_modal_rect(desired_w, 168.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);

    let prompt = if guard.always_only {
        tf(lang, StrKey::ModalCloseTabPromptAlways, &[("title", tab_title)])
    } else {
        tf(lang, StrKey::ModalCloseTabPromptActive, &[("title", tab_title)])
    };
    let prompt_lines =
        wrap_modal_text_with_advance(&prompt, preview_inner_w, prompt_scale, ui_char_w);

    // Up to 3 structured context rows: Coding Agent (name + status), Program, Directory.
    let mut detail_rows: Vec<(String, bool)> = Vec::new();
    if let Some((agent_name, status)) = &guard.active_agent {
        let status_lbl = match status {
            TabAgentStatus::Working => t(lang, StrKey::ModalCloseTabAgentWorking),
            TabAgentStatus::Blocked => t(lang, StrKey::ModalCloseTabAgentBlocked),
            TabAgentStatus::Idle
            | TabAgentStatus::Done
            | TabAgentStatus::Error
            | TabAgentStatus::None => t(lang, StrKey::ModalCloseTabAgentIdle),
        };
        let row = tf(
            lang,
            StrKey::ModalCloseTabRowAgent,
            &[("agent", agent_name.as_str()), ("status", status_lbl)],
        );
        detail_rows.push((row, true));
    }
    if guard.has_running_command {
        let prog = guard
            .program_name
            .as_deref()
            .unwrap_or_else(|| t(lang, StrKey::ModalCloseTabProgramGeneric));
        let row = tf(lang, StrKey::ModalCloseTabRowProgram, &[("program", prog)]);
        detail_rows.push((row, true));
    }
    if let Some(cwd) = &guard.cwd {
        let row = tf(
            lang,
            StrKey::ModalCloseTabRowDirectory,
            &[("cwd", cwd.as_str())],
        );
        detail_rows.push((row, false));
    }

    let mut wrapped_details: Vec<(String, bool)> = Vec::new();
    for (row, bold) in detail_rows {
        for line in wrap_modal_text_with_advance(&row, preview_inner_w, detail_scale, ui_char_w) {
            wrapped_details.push((line, bold));
        }
    }

    let detail_gap = if wrapped_details.is_empty() { 0.0 } else { 8.0 };
    let needed_h = (header_off
        + (prompt_lines.len().max(1) as f32) * prompt_lh
        + detail_gap
        + (wrapped_details.len() as f32) * detail_lh
        + 16.0
        + btn_h
        + 12.0)
        .max(168.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let confirm_lbl = t(lang, StrKey::ModalCloseTabConfirmBtn);
    let max_each = ((inner_w - 8.0) * 0.5).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 88.0, max_each, ui_char_w);
    let confirm_w = measure_button_width_scaled(confirm_lbl, false, 108.0, max_each, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + header_off + prompt_lh);

    let mut static_labels = Vec::with_capacity(prompt_lines.len() + wrapped_details.len());
    let mut y = modal_rect.y + header_off;
    for (idx, line) in prompt_lines.into_iter().enumerate() {
        if idx > 0 && y + prompt_lh * 0.75 > btn_y - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: false,
            scale: prompt_scale,
        });
        y += prompt_lh;
    }
    if !wrapped_details.is_empty() {
        y += 6.0;
        for (line, bold) in wrapped_details {
            if y + detail_lh * 0.75 > btn_y - 4.0 {
                break;
            }
            static_labels.push(ModalLabelVisual {
                x: modal_rect.x + pad,
                y,
                max_w: inner_w,
                text: line,
                bold,
                muted: !bold,
                danger: false,
                scale: detail_scale,
            });
            y += detail_lh;
        }
    }

    let confirm_act = ModalAction::CloseTabConfirm(tab_id.to_string());
    let static_buttons = vec![
        ModalButtonVisual {
            rect: RectF::new(
                modal_rect.right() - confirm_w - cancel_w - 20.0,
                btn_y,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::CloseTabCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::CloseTabCancel),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - confirm_w - 12.0, btn_y, confirm_w, btn_h),
            label: confirm_lbl.to_string(),
            target: confirm_act.clone(),
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &confirm_act),
            danger: true,
            ui_icon: None,
            checkbox: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalCloseTabTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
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

pub(super) fn build_confirm_quit_modal(input: &ModalLayoutInput<'_>, remaining_secs: u8) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (480.0 * ui.scale.clamp(1.0, 1.45)).max(480.0);
    let pad = 12.0_f32;
    let gap = 8.0_f32;
    let btn_h = ui.row_h;
    let primary_scale = 0.9_f32;
    let secondary_scale = 0.82_f32;
    let primary_lh = ui_line_h.max(20.0);
    let secondary_lh = ui.sub_label_h.max(18.0);
    let header_off = ui.header_h + 8.0;
    let rem = remaining_secs.max(1);
    let rem_str = rem.to_string();

    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let stop_lbl = t(lang, StrKey::ModalQuitStopServerBtn);
    let keep_label = tf(lang, StrKey::ModalQuitKeepServerBtn, &[("secs", &rem_str)]);

    let preview_w = clamp_modal_rect(desired_w, 176.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let cancel_w_need =
        measure_button_width_scaled(cancel_lbl, false, 72.0, preview_inner_w, ui_char_w);
    let stop_w_need =
        measure_button_width_scaled(stop_lbl, false, 128.0, preview_inner_w, ui_char_w);
    let keep_w_need =
        measure_button_width_scaled(&keep_label, false, 148.0, preview_inner_w, ui_char_w);
    let stacked_buttons = preview_inner_w < 340.0
        || (cancel_w_need + stop_w_need + keep_w_need + gap * 2.0) > preview_inner_w;
    let buttons_block_h = if stacked_buttons {
        btn_h * 2.0 + gap
    } else {
        btn_h
    };
    let primary_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::ModalQuitPrompt),
        preview_inner_w,
        primary_scale,
        ui_char_w,
    );
    let secondary_text = tf(lang, StrKey::ModalQuitCountdown, &[("secs", &rem_str)]);
    let secondary_lines = wrap_modal_text_with_advance(
        &secondary_text,
        preview_inner_w,
        secondary_scale,
        ui_char_w,
    );
    let body_h = (primary_lines.len().max(1) as f32) * primary_lh
        + 4.0
        + (secondary_lines.len().max(1) as f32) * secondary_lh;
    let needed_h = (header_off + body_h + 16.0 + buttons_block_h + 12.0).max(168.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_block_top =
        (modal_rect.bottom() - buttons_block_h - 12.0).max(modal_rect.y + header_off + primary_lh);

    let mut static_labels = Vec::with_capacity(primary_lines.len() + secondary_lines.len());
    let mut y = modal_rect.y + header_off;
    for (idx, line) in primary_lines.into_iter().enumerate() {
        if idx > 0 && y + primary_lh * 0.75 > btn_block_top - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: false,
            scale: primary_scale,
        });
        y += primary_lh;
    }
    y += 4.0;
    for line in secondary_lines {
        if y + secondary_lh * 0.75 > btn_block_top - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: true,
            danger: false,
            scale: secondary_scale,
        });
        y += secondary_lh;
    }

    let static_buttons = if stacked_buttons {
        let half_w = ((inner_w - gap) * 0.5).max(0.0);
        let row2_y = btn_block_top + btn_h + gap;
        vec![
            ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad, btn_block_top, inner_w, btn_h),
                label: keep_label,
                target: ModalAction::QuitKeepServerConfirm,
                enabled: true,
                active: true,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitKeepServerConfirm),
                danger: false,
                ui_icon: None,
                checkbox: None,
            },
            ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad, row2_y, half_w, btn_h),
                label: cancel_lbl.to_string(),
                target: ModalAction::QuitCancel,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitCancel),
                danger: false,
                ui_icon: None,
                checkbox: None,
            },
            ModalButtonVisual {
                rect: RectF::new(modal_rect.x + pad + half_w + gap, row2_y, half_w, btn_h),
                label: stop_lbl.to_string(),
                target: ModalAction::QuitAndStopServerConfirm,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(
                    input.hovered_target,
                    &ModalAction::QuitAndStopServerConfirm,
                ),
                danger: true,
                ui_icon: None,
                checkbox: None,
            },
        ]
    } else {
        let cancel_w = cancel_w_need;
        let stop_w = stop_w_need;
        let keep_w = (inner_w - cancel_w - stop_w - gap * 2.0).max(keep_w_need.min(inner_w));
        let x0 = modal_rect.x + pad;
        let x1 = x0 + cancel_w + gap;
        let x2 = x1 + stop_w + gap;
        vec![
            ModalButtonVisual {
                rect: RectF::new(x0, btn_block_top, cancel_w, btn_h),
                label: cancel_lbl.to_string(),
                target: ModalAction::QuitCancel,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitCancel),
                danger: false,
                ui_icon: None,
                checkbox: None,
            },
            ModalButtonVisual {
                rect: RectF::new(x1, btn_block_top, stop_w, btn_h),
                label: stop_lbl.to_string(),
                target: ModalAction::QuitAndStopServerConfirm,
                enabled: true,
                active: false,
                hovered: is_modal_hovered(
                    input.hovered_target,
                    &ModalAction::QuitAndStopServerConfirm,
                ),
                danger: true,
                ui_icon: None,
                checkbox: None,
            },
            ModalButtonVisual {
                rect: RectF::new(x2, btn_block_top, keep_w, btn_h),
                label: keep_label,
                target: ModalAction::QuitKeepServerConfirm,
                enabled: true,
                active: true,
                hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitKeepServerConfirm),
                danger: false,
                ui_icon: None,
                checkbox: None,
            },
        ]
    };

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalQuitTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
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

pub(super) fn build_confirm_close_other_tabs_modal(
    input: &ModalLayoutInput<'_>,
    count: usize,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (430.0 * ui.scale.clamp(1.0, 1.45)).max(430.0);
    let pad = 12.0_f32;
    let btn_h = ui.row_h;
    let prompt_scale = 0.9_f32;
    let prompt_lh = ui_line_h.max(20.0);
    let header_off = ui.header_h + 10.0;
    let count_str = count.to_string();
    let prompt = tf(
        lang,
        StrKey::ModalCloseOtherTabsPrompt,
        &[("count", count_str.as_str())],
    );
    let preview_w = clamp_modal_rect(desired_w, 152.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let lines = wrap_modal_text_with_advance(&prompt, preview_inner_w, prompt_scale, ui_char_w);
    let needed_h = (header_off + (lines.len().max(1) as f32) * prompt_lh + 16.0 + btn_h + 12.0)
        .max(152.0);
    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let confirm_lbl = t(lang, StrKey::ModalCloseOtherTabsConfirmBtn);
    let max_each = ((inner_w - 8.0) * 0.5).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 88.0, max_each, ui_char_w);
    let confirm_w = measure_button_width_scaled(confirm_lbl, false, 108.0, max_each, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + header_off + prompt_lh);

    let mut static_labels = Vec::with_capacity(lines.len());
    let mut y = modal_rect.y + header_off;
    for line in lines {
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: false,
            scale: prompt_scale,
        });
        y += prompt_lh;
    }

    let static_buttons = vec![
        ModalButtonVisual {
            rect: RectF::new(
                modal_rect.right() - confirm_w - cancel_w - 20.0,
                btn_y,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::CloseOtherTabsCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::CloseOtherTabsCancel),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - confirm_w - 12.0, btn_y, confirm_w, btn_h),
            label: confirm_lbl.to_string(),
            target: ModalAction::CloseOtherTabsConfirm,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::CloseOtherTabsConfirm),
            danger: true,
            ui_icon: None,
            checkbox: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalCloseOtherTabsTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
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

pub(super) fn build_confirm_quit_stop_server_modal(input: &ModalLayoutInput<'_>) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (430.0 * ui.scale.clamp(1.0, 1.45)).max(430.0);
    let pad = 12.0_f32;
    let btn_h = ui.row_h;
    let primary_scale = 0.9_f32;
    let secondary_scale = 0.82_f32;
    let primary_lh = ui_line_h.max(20.0);
    let secondary_lh = ui.sub_label_h.max(18.0);
    let header_off = ui.header_h + 8.0;

    let preview_w = clamp_modal_rect(desired_w, 164.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let primary_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::ModalQuitStopPrompt),
        preview_inner_w,
        primary_scale,
        ui_char_w,
    );
    let secondary_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::ModalQuitStopDetail),
        preview_inner_w,
        secondary_scale,
        ui_char_w,
    );
    let body_h = (primary_lines.len().max(1) as f32) * primary_lh
        + 4.0
        + (secondary_lines.len().max(1) as f32) * secondary_lh;
    let needed_h = (header_off + body_h + 16.0 + btn_h + 12.0).max(164.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let confirm_lbl = t(lang, StrKey::ModalQuitStopConfirmBtn);
    let max_each = ((inner_w - 8.0) * 0.5).max(0.0);
    let cancel_w = measure_button_width_scaled(cancel_lbl, false, 88.0, max_each, ui_char_w);
    let confirm_w = measure_button_width_scaled(confirm_lbl, false, 112.0, max_each, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + header_off + primary_lh);

    let mut static_labels = Vec::with_capacity(primary_lines.len() + secondary_lines.len());
    let mut y = modal_rect.y + header_off;
    for (idx, line) in primary_lines.into_iter().enumerate() {
        if idx > 0 && y + primary_lh * 0.75 > btn_y - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: false,
            scale: primary_scale,
        });
        y += primary_lh;
    }
    y += 4.0;
    for line in secondary_lines {
        if y + secondary_lh * 0.75 > btn_y - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: true,
            danger: false,
            scale: secondary_scale,
        });
        y += secondary_lh;
    }

    let static_buttons = vec![
        ModalButtonVisual {
            rect: RectF::new(
                modal_rect.right() - confirm_w - cancel_w - 20.0,
                btn_y,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::QuitStopServerCancel,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitStopServerCancel),
            danger: false,
            ui_icon: None,
            checkbox: None,
        },
        ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - confirm_w - 12.0, btn_y, confirm_w, btn_h),
            label: confirm_lbl.to_string(),
            target: ModalAction::QuitStopServerConfirm,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::QuitStopServerConfirm),
            danger: true,
            ui_icon: None,
            checkbox: None,
        },
    ];

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::ModalQuitStopTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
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

pub(super) fn build_notice_modal(input: &ModalLayoutInput<'_>, title: &str, message: &str) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let ui_line_h = input.effective_line_height();
    let desired_w = (400.0 * ui.scale.clamp(1.0, 1.45)).max(400.0);
    let pad = 12.0_f32;
    let scale = 0.88_f32;
    let line_h = ui_line_h.max(20.0);
    let btn_h = ui.row_h;
    let header_off = ui.header_h + 10.0;

    let preview_w = clamp_modal_rect(desired_w, 156.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let wrapped = wrap_modal_text_with_advance(message, preview_inner_w, scale, ui_char_w);
    let needed_h =
        (header_off + (wrapped.len().max(1) as f32) * line_h + 16.0 + btn_h + 12.0).max(156.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let ok_lbl = t(lang, StrKey::CommonOk);
    let btn_w = measure_button_width_scaled(ok_lbl, false, 84.0, inner_w, ui_char_w);
    let btn_y = (modal_rect.bottom() - btn_h - 12.0).max(modal_rect.y + header_off + line_h);

    let mut static_labels = Vec::with_capacity(wrapped.len());
    for (idx, line) in wrapped.into_iter().enumerate() {
        let y = modal_rect.y + header_off + (idx as f32) * line_h;
        if idx > 0 && y + line_h * 0.75 > btn_y - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: false,
            scale,
        });
    }

    let static_buttons = vec![ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - btn_w - 12.0, btn_y, btn_w, btn_h),
        label: ok_lbl.to_string(),
        target: ModalAction::DismissNotice,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::DismissNotice),
        danger: false,
        ui_icon: None,
        checkbox: None,
    }];

    ModalLayout {
        backdrop_dismissible: true,
        modal_rect,
        title: title.to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: None,
        scroll_content_h: 0.0,
        scroll_y: 0.0,
        scroll_cards: Vec::new(),
        scroll_labels: Vec::new(),
        scroll_buttons: Vec::new(),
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

pub(super) struct FooterBtnSpec {
    pub(super) label: String,
    pub(super) target: ModalAction,
    pub(super) enabled: bool,
    pub(super) active: bool,
    pub(super) danger: bool,
    pub(super) ui_icon: Option<UiIconId>,
    pub(super) min_w: f32,
}

pub(super) fn footer_rows_needed(
    specs: &[FooterBtnSpec],
    inner_w: f32,
    gap: f32,
    ui_char_w: &UiFontMetrics,
) -> usize {
    if specs.is_empty() {
        return 0;
    }
    let total: f32 = specs
        .iter()
        .map(|s| measure_button_width_scaled(&s.label, s.ui_icon.is_some(), s.min_w, inner_w, ui_char_w))
        .sum::<f32>()
        + gap * (specs.len().saturating_sub(1) as f32);
    if total <= inner_w + 0.5 || specs.len() <= 1 {
        1
    } else {
        2
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn layout_footer_buttons(
    specs: Vec<FooterBtnSpec>,
    x0: f32,
    y0: f32,
    inner_w: f32,
    btn_h: f32,
    gap: f32,
    hovered_target: Option<&HitTarget>,
    ui_char_w: &UiFontMetrics,
) -> Vec<ModalButtonVisual> {
    if specs.is_empty() {
        return Vec::new();
    }
    let widths: Vec<f32> = specs
        .iter()
        .map(|s| measure_button_width_scaled(&s.label, s.ui_icon.is_some(), s.min_w, inner_w, ui_char_w))
        .collect();
    let total: f32 = widths.iter().sum::<f32>() + gap * (specs.len().saturating_sub(1) as f32);

    let mut out = Vec::with_capacity(specs.len());
    if total <= inner_w + 0.5 || specs.len() <= 1 {
        let mut x = x0 + (inner_w - total).max(0.0);
        for (spec, w) in specs.into_iter().zip(widths) {
            let hovered = is_modal_hovered(hovered_target, &spec.target);
            out.push(ModalButtonVisual {
                rect: RectF::new(x, y0, w.min(inner_w), btn_h),
                label: spec.label,
                target: spec.target,
                enabled: spec.enabled,
                active: spec.active,
                hovered,
                danger: spec.danger,
                ui_icon: spec.ui_icon,
                checkbox: None,
            });
            x += w + gap;
        }
    } else {
        let split = specs.len().div_ceil(2);
        let (row1, row2) = specs.split_at(split);
        for (row_idx, row_specs) in [row1, row2].into_iter().enumerate() {
            if row_specs.is_empty() {
                continue;
            }
            let ry = y0 + (row_idx as f32) * (btn_h + gap);
            let count = row_specs.len() as f32;
            let each_w = ((inner_w - gap * (count - 1.0)) / count).max(0.0);
            for (col_idx, spec) in row_specs.iter().enumerate() {
                let bx = x0 + (col_idx as f32) * (each_w + gap);
                let hovered = is_modal_hovered(hovered_target, &spec.target);
                out.push(ModalButtonVisual {
                    rect: RectF::new(bx, ry, each_w, btn_h),
                    label: spec.label.clone(),
                    target: spec.target.clone(),
                    enabled: spec.enabled,
                    active: spec.active,
                    hovered,
                    danger: spec.danger,
                    ui_icon: spec.ui_icon,
                    checkbox: None,
                });
            }
        }
    }
    out
}
