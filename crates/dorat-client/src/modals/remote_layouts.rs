use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::icons::UiIconId;

use crate::chrome::RectF;
use crate::render_scene::UiFontMetrics;
use crate::text_field::TextFieldState;
use crate::transport::RemoteConnectStage;

use super::{
    ModalAction, ModalButtonVisual, ModalLabelVisual, ModalLayout, ModalLayoutInput,
    ModalProgressBarVisual, ModalTextFieldVisual, RemoteStopReason, clamp_modal_rect,
    is_modal_hovered, measure_button_width_scaled, measure_checkbox_width_scaled,
    wrap_modal_text_with_advance,
};
use super::dialog_layouts::{FooterBtnSpec, footer_rows_needed, layout_footer_buttons};

pub(super) fn build_remote_connecting_modal(
    input: &ModalLayoutInput<'_>,
    host_display: &str,
    stage: RemoteConnectStage,
    progress_pct: u8,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let desired_w = (456.0 * ui.scale.clamp(1.0, 1.45)).max(456.0);
    let pad = 14.0_f32;
    let gap = 8.0_f32;
    let btn_h = ui.row_h;
    let detail_scale = 0.86_f32;
    let detail_lh = ui.sub_label_h.max(18.0);
    let header_off = ui.header_h + 6.0;
    let host_lh = (ui.label_row_h + 2.0).max(22.0);
    let progress_lh = ui.label_row_h.max(20.0);

    let stage_detail = match stage {
        RemoteConnectStage::Dialing => tf(
            lang,
            StrKey::RemoteConnectingDialing,
            &[("host", host_display)],
        ),
        RemoteConnectStage::Authenticating => {
            t(lang, StrKey::RemoteConnectingAuthenticating).to_string()
        }
        RemoteConnectStage::Syncing => t(lang, StrKey::RemoteConnectingSyncing).to_string(),
        RemoteConnectStage::StartingLocal => {
            t(lang, StrKey::RemoteConnectingStartingLocal).to_string()
        }
    };

    let specs = vec![
        FooterBtnSpec {
            label: t(lang, StrKey::RemoteBtnSwitchToLocal).to_string(),
            target: ModalAction::SwitchToLocal,
            enabled: stage != RemoteConnectStage::StartingLocal,
            active: true,
            danger: false,
            ui_icon: None,
            min_w: 112.0,
        },
        FooterBtnSpec {
            label: t(lang, StrKey::CommonQuit).to_string(),
            target: ModalAction::QuitFromRemoteModal,
            enabled: true,
            active: false,
            danger: false,
            ui_icon: None,
            min_w: 76.0,
        },
    ];

    let preview_w = clamp_modal_rect(desired_w, 190.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let detail_lines =
        wrap_modal_text_with_advance(&stage_detail, preview_inner_w, detail_scale, ui_char_w);
    let btn_rows = footer_rows_needed(&specs, preview_inner_w, gap, ui_char_w);
    let buttons_block_h = (btn_rows as f32) * btn_h + (btn_rows.saturating_sub(1) as f32) * gap;
    let needed_h = (header_off
        + host_lh
        + progress_lh
        + (detail_lines.len().max(1) as f32) * detail_lh
        + 18.0
        + buttons_block_h
        + 14.0)
        .max(178.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_block_top = (modal_rect.bottom() - buttons_block_h - 14.0)
        .max(modal_rect.y + header_off + host_lh + progress_lh);

    let mut static_labels = Vec::new();
    let mut y = modal_rect.y + header_off;
    static_labels.push(ModalLabelVisual {
        x: modal_rect.x + pad,
        y,
        max_w: inner_w,
        text: host_display.to_string(),
        bold: false,
        muted: true,
        danger: false,
        scale: 0.84,
    });
    y += host_lh;

    let pct_label = format!("{progress_pct}%");
    let pct_w = (38.0 * ui.scale.max(1.0)).max(38.0);
    let bar_w = (inner_w - pct_w - 8.0).max(40.0);
    let static_progress_bars = vec![ModalProgressBarVisual {
        rect: RectF::new(modal_rect.x + pad, y + 3.0, bar_w, 8.0),
        progress: (f32::from(progress_pct) / 100.0).clamp(0.0, 1.0),
        danger: false,
        active: true,
    }];
    static_labels.push(ModalLabelVisual {
        x: modal_rect.x + pad + bar_w + 8.0,
        y: y - 1.0,
        max_w: pct_w,
        text: pct_label,
        bold: true,
        muted: false,
        danger: false,
        scale: 0.82,
    });
    y += progress_lh;

    for line in detail_lines {
        if y + detail_lh * 0.75 > btn_block_top - 4.0 {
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
            scale: detail_scale,
        });
        y += detail_lh;
    }

    let static_buttons = layout_footer_buttons(
        specs,
        modal_rect.x + pad,
        btn_block_top,
        inner_w,
        btn_h,
        gap,
        input.hovered_target,
        ui_char_w,
    );

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::RemoteConnectingTitle).to_string(),
        close_button: None,
        sidebar_rect: None,
        static_cards: Vec::new(),
        static_progress_bars,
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

pub(super) fn build_remote_connect_failed_modal(
    input: &ModalLayoutInput<'_>,
    host_display: &str,
    summary: &str,
    detail: &str,
    retryable: bool,
    can_edit_url: bool,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let desired_w = (480.0 * ui.scale.clamp(1.0, 1.45)).max(480.0);
    let pad = 14.0_f32;
    let gap = 8.0_f32;
    let btn_h = ui.row_h;
    let summary_scale = 0.88_f32;
    let detail_scale = 0.82_f32;
    let summary_lh = ui.label_row_h.max(19.0);
    let detail_lh = ui.sub_label_h.max(17.0);
    let header_off = ui.header_h + 6.0;

    let mut specs = Vec::new();
    if retryable {
        specs.push(FooterBtnSpec {
            label: t(lang, StrKey::CommonRetry).to_string(),
            target: ModalAction::RetryRemoteConnect,
            enabled: true,
            active: false,
            danger: false,
            ui_icon: None,
            min_w: 76.0,
        });
    }
    if can_edit_url {
        specs.push(FooterBtnSpec {
            label: t(lang, StrKey::RemoteBtnEditUrl).to_string(),
            target: ModalAction::EditRemoteLoginUrl,
            enabled: true,
            active: false,
            danger: false,
            ui_icon: None,
            min_w: 84.0,
        });
    }
    specs.push(FooterBtnSpec {
        label: t(lang, StrKey::RemoteBtnSwitchToLocal).to_string(),
        target: ModalAction::SwitchToLocal,
        enabled: true,
        active: true,
        danger: false,
        ui_icon: None,
        min_w: 112.0,
    });
    specs.push(FooterBtnSpec {
        label: t(lang, StrKey::CommonQuit).to_string(),
        target: ModalAction::QuitFromRemoteModal,
        enabled: true,
        active: false,
        danger: true,
        ui_icon: None,
        min_w: 72.0,
    });

    let preview_w = clamp_modal_rect(desired_w, 210.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let summary_lines =
        wrap_modal_text_with_advance(summary, preview_inner_w, summary_scale, ui_char_w);
    let show_detail = !detail.trim().is_empty() && detail.trim() != summary.trim();
    let detail_lines = if show_detail {
        wrap_modal_text_with_advance(detail, preview_inner_w, detail_scale, ui_char_w)
    } else {
        Vec::new()
    };
    let btn_rows = footer_rows_needed(&specs, preview_inner_w, gap, ui_char_w);
    let buttons_block_h = (btn_rows as f32) * btn_h + (btn_rows.saturating_sub(1) as f32) * gap;
    let host_lh = ui.label_row_h.max(20.0);
    let body_h = host_lh
        + (summary_lines.len().max(1) as f32) * summary_lh
        + if detail_lines.is_empty() {
            0.0
        } else {
            4.0 + (detail_lines.len() as f32) * detail_lh
        };
    let needed_h = (header_off + body_h + 18.0 + buttons_block_h + 14.0).max(176.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_block_top = (modal_rect.bottom() - buttons_block_h - 14.0)
        .max(modal_rect.y + header_off + host_lh + summary_lh);

    let mut static_labels = Vec::new();
    let mut y = modal_rect.y + header_off;
    if !host_display.trim().is_empty() {
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: host_display.to_string(),
            bold: false,
            muted: true,
            danger: false,
            scale: 0.84,
        });
        y += host_lh;
    }
    for (idx, line) in summary_lines.into_iter().enumerate() {
        if idx > 0 && y + summary_lh * 0.75 > btn_block_top - 4.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: true,
            scale: summary_scale,
        });
        y += summary_lh;
    }
    if !detail_lines.is_empty() {
        y += 4.0;
        for line in detail_lines {
            if y + detail_lh * 0.75 > btn_block_top - 4.0 {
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
                scale: detail_scale,
            });
            y += detail_lh;
        }
    }

    let static_buttons = layout_footer_buttons(
        specs,
        modal_rect.x + pad,
        btn_block_top,
        inner_w,
        btn_h,
        gap,
        input.hovered_target,
        ui_char_w,
    );

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::RemoteConnectFailedTitle).to_string(),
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

pub(super) fn build_remote_server_stopped_modal(
    input: &ModalLayoutInput<'_>,
    host_display: &str,
    reason: RemoteStopReason,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let (title_key, body_key) = match reason {
        RemoteStopReason::HostStopped => {
            (StrKey::RemoteStoppedHostTitle, StrKey::RemoteStoppedHostBody)
        }
        RemoteStopReason::RemoteDisabled => (
            StrKey::RemoteStoppedDisabledTitle,
            StrKey::RemoteStoppedDisabledBody,
        ),
        RemoteStopReason::CredentialsRevoked => (
            StrKey::RemoteStoppedRevokedTitle,
            StrKey::RemoteStoppedRevokedBody,
        ),
    };

    let desired_w = (468.0 * ui.scale.clamp(1.0, 1.45)).max(468.0);
    let pad = 14.0_f32;
    let gap = 8.0_f32;
    let btn_h = ui.row_h;
    let body_scale = 0.88_f32;
    let body_lh = ui.label_row_h.max(19.0);
    let header_off = ui.header_h + 6.0;
    let host_lh = ui.label_row_h.max(20.0);

    let specs = vec![
        FooterBtnSpec {
            label: t(lang, StrKey::RemoteBtnLoginToRemote).to_string(),
            target: ModalAction::OpenRemoteLoginFromStopped,
            enabled: true,
            active: false,
            danger: false,
            ui_icon: Some(UiIconId::Globe),
            min_w: 120.0,
        },
        FooterBtnSpec {
            label: t(lang, StrKey::RemoteBtnSwitchToLocal).to_string(),
            target: ModalAction::SwitchToLocal,
            enabled: true,
            active: true,
            danger: false,
            ui_icon: None,
            min_w: 112.0,
        },
    ];

    let preview_w = clamp_modal_rect(desired_w, 190.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let body_lines =
        wrap_modal_text_with_advance(t(lang, body_key), preview_inner_w, body_scale, ui_char_w);
    let btn_rows = footer_rows_needed(&specs, preview_inner_w, gap, ui_char_w);
    let buttons_block_h = (btn_rows as f32) * btn_h + (btn_rows.saturating_sub(1) as f32) * gap;
    let needed_h = (header_off
        + host_lh
        + (body_lines.len().max(1) as f32) * body_lh
        + 18.0
        + buttons_block_h
        + 14.0)
        .max(174.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);
    let btn_block_top = (modal_rect.bottom() - buttons_block_h - 14.0)
        .max(modal_rect.y + header_off + host_lh + body_lh);

    let mut static_labels = Vec::new();
    let mut y = modal_rect.y + header_off;
    if !host_display.trim().is_empty() {
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: host_display.to_string(),
            bold: false,
            muted: true,
            danger: false,
            scale: 0.84,
        });
        y += host_lh;
    }
    for (idx, line) in body_lines.into_iter().enumerate() {
        if idx > 0 && y + body_lh * 0.75 > btn_block_top - 4.0 {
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
            scale: body_scale,
        });
        y += body_lh;
    }

    let static_buttons = layout_footer_buttons(
        specs,
        modal_rect.x + pad,
        btn_block_top,
        inner_w,
        btn_h,
        gap,
        input.hovered_target,
        ui_char_w,
    );

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, title_key).to_string(),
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

pub(super) fn build_remote_login_modal(
    input: &ModalLayoutInput<'_>,
    url_field: &TextFieldState,
    remember: bool,
    error_message: Option<&str>,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let desired_w = (480.0 * ui.scale.clamp(1.0, 1.45)).max(480.0);
    let pad = 14.0_f32;
    let gap = 8.0_f32;
    let header_h = ui.header_h;
    let field_h = ui.row_h;
    let btn_h = ui.row_h;
    let label_scale = 0.85_f32;
    let err_scale = 0.82_f32;
    let prompt_lh = ui.sub_label_h.max(18.0);
    let err_lh = (ui.cell_h * 0.82 + 4.0).round().max(16.0);

    let rem_lbl = t(lang, StrKey::RemoteLoginRememberCheckbox);
    let cancel_lbl = t(lang, StrKey::CommonCancel);
    let login_lbl = t(lang, StrKey::CommonLogin);

    let preview_w = clamp_modal_rect(desired_w, 210.0, input.win_w, input.win_h).w;
    let preview_inner_w = (preview_w - pad * 2.0).max(0.0);
    let prompt_lines = wrap_modal_text_with_advance(
        t(lang, StrKey::RemoteLoginUrlLabel),
        preview_inner_w,
        label_scale,
        ui_char_w,
    );
    let err_text = error_message.or(url_field.error.as_deref());
    let err_lines = err_text
        .map(|e| wrap_modal_text_with_advance(e, preview_inner_w, err_scale, ui_char_w))
        .unwrap_or_default();

    let cb_w = measure_checkbox_width_scaled(rem_lbl, preview_inner_w, ui_char_w);
    let cancel_w =
        measure_button_width_scaled(cancel_lbl, false, 78.0, preview_inner_w * 0.45, ui_char_w);
    let login_w =
        measure_button_width_scaled(login_lbl, false, 82.0, preview_inner_w * 0.45, ui_char_w);
    let single_footer_row = cb_w + cancel_w + login_w + gap * 2.0 <= preview_inner_w + 0.5;
    let footer_block_h = if single_footer_row {
        btn_h
    } else {
        btn_h * 2.0 + gap
    };

    let err_h = if err_lines.is_empty() {
        0.0
    } else {
        6.0 + (err_lines.len() as f32) * err_lh
    };
    let needed_h = (header_h
        + 8.0
        + (prompt_lines.len().max(1) as f32) * prompt_lh
        + 4.0
        + field_h
        + err_h
        + 16.0
        + footer_block_h
        + 14.0)
        .max(182.0);

    let modal_rect = clamp_modal_rect(desired_w, needed_h, input.win_w, input.win_h);
    let inner_w = (modal_rect.w - pad * 2.0).max(0.0);

    let close_sz = (header_h - 12.0).clamp(22.0, 32.0);
    let close_button = (modal_rect.w >= 40.0).then(|| ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - close_sz - 8.0,
            modal_rect.y + (header_h - close_sz) * 0.5,
            close_sz,
            close_sz,
        ),
        label: String::new(),
        target: ModalAction::CancelRemoteLogin,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::CancelRemoteLogin),
        danger: false,
        ui_icon: Some(UiIconId::Close),
        checkbox: None,
    });

    let mut static_labels = Vec::new();
    let mut y = modal_rect.y + header_h + 8.0;
    for line in prompt_lines {
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: true,
            danger: false,
            scale: label_scale,
        });
        y += prompt_lh;
    }
    y += 4.0;

    let rev_lbl = if url_field.reveal_password {
        t(lang, StrKey::CommonHide)
    } else {
        t(lang, StrKey::CommonShow)
    };
    let rev_w =
        measure_button_width_scaled(rev_lbl, false, 54.0, (inner_w * 0.30).max(54.0), ui_char_w);
    let field_w = (inner_w - rev_w - 6.0).max(40.0);
    let reveal_button = Some(ModalButtonVisual {
        rect: RectF::new(modal_rect.x + pad + field_w + 6.0, y, rev_w, field_h),
        label: rev_lbl.to_string(),
        target: ModalAction::ToggleRemoteLoginReveal,
        enabled: true,
        active: url_field.reveal_password,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::ToggleRemoteLoginReveal),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });
    let static_fields = vec![ModalTextFieldVisual {
        rect: RectF::new(modal_rect.x + pad, y, field_w, field_h),
        field: url_field.clone(),
        focused: true,
        target: ModalAction::RemoteLoginFocusUrl,
        reveal_button,
    }];
    y += field_h + 6.0;

    let footer_top = (modal_rect.bottom() - footer_block_h - 14.0).max(y + 4.0);
    for line in err_lines {
        if y + err_lh * 0.75 > footer_top - 2.0 {
            break;
        }
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + pad,
            y,
            max_w: inner_w,
            text: line,
            bold: false,
            muted: false,
            danger: true,
            scale: err_scale,
        });
        y += err_lh;
    }

    let mut static_buttons = Vec::with_capacity(3);
    if single_footer_row {
        let cb_rect = RectF::new(
            modal_rect.x + pad,
            footer_top,
            (inner_w - cancel_w - login_w - gap * 2.0).max(0.0),
            btn_h,
        );
        static_buttons.push(ModalButtonVisual {
            rect: cb_rect,
            label: rem_lbl.to_string(),
            target: ModalAction::ToggleRememberRemoteLogin,
            enabled: true,
            active: remember,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::ToggleRememberRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: Some(remember),
        });
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(
                modal_rect.right() - pad - login_w - cancel_w - gap,
                footer_top,
                cancel_w,
                btn_h,
            ),
            label: cancel_lbl.to_string(),
            target: ModalAction::CancelRemoteLogin,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::CancelRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: None,
        });
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - pad - login_w, footer_top, login_w, btn_h),
            label: login_lbl.to_string(),
            target: ModalAction::SubmitRemoteLogin,
            enabled: true,
            active: true,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::SubmitRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: None,
        });
    } else {
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(modal_rect.x + pad, footer_top, inner_w, btn_h),
            label: rem_lbl.to_string(),
            target: ModalAction::ToggleRememberRemoteLogin,
            enabled: true,
            active: remember,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::ToggleRememberRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: Some(remember),
        });
        let row2_y = footer_top + btn_h + gap;
        let max_each = ((inner_w - gap) * 0.5).max(0.0);
        let cw = cancel_w.min(max_each);
        let lw = login_w.min(max_each);
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - pad - lw - cw - gap, row2_y, cw, btn_h),
            label: cancel_lbl.to_string(),
            target: ModalAction::CancelRemoteLogin,
            enabled: true,
            active: false,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::CancelRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: None,
        });
        static_buttons.push(ModalButtonVisual {
            rect: RectF::new(modal_rect.right() - pad - lw, row2_y, lw, btn_h),
            label: login_lbl.to_string(),
            target: ModalAction::SubmitRemoteLogin,
            enabled: true,
            active: true,
            hovered: is_modal_hovered(input.hovered_target, &ModalAction::SubmitRemoteLogin),
            danger: false,
            ui_icon: None,
            checkbox: None,
        });
    }

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: t(lang, StrKey::RemoteLoginTitle).to_string(),
        close_button,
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
