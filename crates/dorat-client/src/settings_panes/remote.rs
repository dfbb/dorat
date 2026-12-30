//! `RemotePane` vertical settings category pane.

use std::time::Instant;

use dorat_core::config::ConfigPatch;
use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::icons::UiIconId;
use dorat_core::protocol::{ClientControl, RemoteTunnelState, TunnelLogLevel, TunnelProvider, WireFrame};
use dorat_core::security::{format_remote_url_with_token, generate_remote_password, MIN_REMOTE_PASSWORD_LEN};

use crate::chrome::RectF;
use crate::modals::{ActiveModal, format_tunnel_log_entry, is_modal_hovered, MAX_VISIBLE_TUNNEL_LOG_LINES, measure_button_width_scaled, ModalAction, ModalButtonVisual, ModalLabelVisual, ModalProgressBarVisual, ModalSectionCard, ModalTextFieldVisual, push_labeled_field, RemoteLoginReturn, SettingsFieldId, tunnel_stage_label, wrap_modal_text_with_advance};
use crate::runtime::ClientAction;
use crate::session_view::{ViewEffects, WindowSessionView};
use crate::view_input::{ConfigCommitPostAction, set_settings_notice};
use super::{PaneBuildContext, PaneBuildOutput, SettingsCategoryPane};

pub(super) struct RemotePane;

impl SettingsCategoryPane for RemotePane {
    fn build(&self, ctx: &PaneBuildContext<'_>) -> PaneBuildOutput {
        let PaneBuildContext {
            input, lang, ui, ui_char_w, content_w, pad, inner_w, row_h, field_h,
            card_header_h, label_h, sub_label_h, small_line_h, gap, fields, ..
        } = *ctx;
        let mut scroll_cards = Vec::new();
        let mut scroll_labels = Vec::new();
        let mut scroll_buttons = Vec::new();
        let mut scroll_fields = Vec::new();
        let mut scroll_progress_bars = Vec::new();
        let mut cy = 0.0_f32;

            // Edge-to-edge full-width Login / Logout button at the very top of Settings -> Remote.
            let top_btn_h = (ui.row_h + 4.0).max(32.0);
            if input.is_remote {
                let logout_act = ModalAction::LogoutFromRemoteHost;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(0.0, cy, content_w, top_btn_h),
                    label: t(lang, StrKey::SettingsRemoteLogoutButton).to_string(),
                    target: logout_act.clone(),
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &logout_act),
                    danger: true,
                    ui_icon: Some(UiIconId::Globe),
                    checkbox: None,
                });
            } else {
                let login_act = ModalAction::OpenRemoteLoginFromSettings;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(0.0, cy, content_w, top_btn_h),
                    label: t(lang, StrKey::SettingsRemoteLoginButton).to_string(),
                    target: login_act.clone(),
                    enabled: true,
                    active: true,
                    hovered: is_modal_hovered(input.hovered_target, &login_act),
                    danger: false,
                    ui_icon: Some(UiIconId::Globe),
                    checkbox: None,
                });
            }
            cy += top_btn_h + 12.0;

            if input.is_remote {
                let card_y = cy;
                cy += card_header_h;
                let host = input
                    .remote_host_label
                    .unwrap_or_else(|| t(lang, StrKey::CommonRemoteServer));
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: tf(lang, StrKey::SettingsRemoteConnectedTo, &[("host", host)]),
                    bold: true,
                    muted: false,
                    danger: false,
                    scale: 0.88,
                });
                cy += (label_h + 2.0).max(22.0);
                let fit_lbl = t(lang, StrKey::ChromeFitRemotePty);
                let fit_w =
                    measure_button_width_scaled(fit_lbl, true, 160.0, inner_w, ui_char_w);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, fit_w, row_h),
                    label: fit_lbl.to_string(),
                    target: ModalAction::FitRemotePty,
                    enabled: true,
                    active: true,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::FitRemotePty),
                    danger: false,
                    ui_icon: Some(UiIconId::Globe),
                    checkbox: None,
                });
                cy += row_h + 8.0;

                // Local Echo Prediction (Mosh) toggle
                let echo_act = ModalAction::ToggleRemoteLocalEcho;
                let echo_lbl = if input.config.remote.local_echo {
                    t(lang, StrKey::SettingsRemoteLocalEchoOn)
                } else {
                    t(lang, StrKey::SettingsRemoteLocalEchoOff)
                };
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, inner_w, row_h),
                    label: echo_lbl.to_string(),
                    target: echo_act.clone(),
                    enabled: true,
                    active: input.config.remote.local_echo,
                    hovered: is_modal_hovered(input.hovered_target, &echo_act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
                cy += row_h + 4.0;
                for line in wrap_modal_text_with_advance(
                    t(lang, StrKey::SettingsRemoteLocalEchoHint),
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
                    rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                    title: Some(t(lang, StrKey::SettingsRemoteServerCardTitle).to_string()),
                });
            } else {
                // Card 1: Remote Access — Local 127.0.0.1 listen, Cloudflare URL, Password,
                // single Remote Access toggle, Progress, and Local Echo toggle.
                let card_y = cy;
                cy += card_header_h;

                // 1. Local Listen Address (strictly 127.0.0.1 only) + editable Port
                let count_str = input.connected_clients.to_string();
                let port_str = input.config.remote.port.to_string();
                let local_str = if let Some(addr) = input.remote_listening {
                    tf(
                        lang,
                        StrKey::SettingsRemoteLocalListenClients,
                        &[("addr", addr), ("count", &count_str)],
                    )
                } else if input.config.remote.enabled {
                    tf(
                        lang,
                        StrKey::SettingsRemoteLocalListenStarting,
                        &[("port", &port_str)],
                    )
                } else {
                    tf(
                        lang,
                        StrKey::SettingsRemoteLocalListenOff,
                        &[("port", &port_str)],
                    )
                };
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: local_str,
                    bold: input.remote_listening.is_some(),
                    muted: input.remote_listening.is_none(),
                    danger: false,
                    scale: 0.84,
                });
                cy += sub_label_h;

                cy = push_labeled_field(
                    &mut scroll_labels,
                    &mut scroll_fields,
                    pad,
                    cy,
                    inner_w,
                    t(lang, StrKey::SettingsRemoteLocalPortLabel),
                    SettingsFieldId::RemotePort,
                    fields,
                    input.hovered_target,
                    false,
                    lang,
                    ui,
                    ui_char_w,
                );
                cy += 6.0;

                // 2. Remote Cloudflare Listen Address + Copy URL
                let (public_text, public_muted) = match input.remote_tunnel {
                    RemoteTunnelState::Connected {
                        provider,
                        public_url,
                        edge_colo,
                        rtt_ms,
                    } => {
                        let mut line = tf(
                            lang,
                            StrKey::SettingsRemoteCloudflareUrl,
                            &[
                                (
                                    "provider",
                                    provider
                                        .unwrap_or(TunnelProvider::Cloudflare)
                                        .display_name(),
                                ),
                                ("url", public_url),
                            ],
                        );
                        if let Some(colo) = edge_colo.as_deref().filter(|c| !c.is_empty()) {
                            line.push_str(&format!(" ({colo})"));
                        }
                        if let Some(rtt) = rtt_ms {
                            line.push_str(&format!(" \u{00B7} {rtt} ms"));
                        }
                        (line, false)
                    }
                    RemoteTunnelState::Reconnecting {
                        provider,
                        public_url: Some(url),
                        ..
                    } => (
                        tf(
                            lang,
                            StrKey::SettingsRemoteCloudflareUrl,
                            &[
                                (
                                    "provider",
                                    provider
                                        .unwrap_or(TunnelProvider::Cloudflare)
                                        .display_name(),
                                ),
                                ("url", url),
                            ],
                        ),
                        true,
                    ),
                    RemoteTunnelState::Connecting { detail, .. } if !detail.trim().is_empty() => (
                        tf(
                            lang,
                            StrKey::SettingsRemoteCloudflareDetail,
                            &[("detail", detail)],
                        ),
                        true,
                    ),
                    RemoteTunnelState::Connecting { .. } => (
                        t(lang, StrKey::SettingsRemoteCloudflareConnecting).to_string(),
                        true,
                    ),
                    RemoteTunnelState::Disabled
                    | RemoteTunnelState::Reconnecting {
                        public_url: None, ..
                    }
                    | RemoteTunnelState::Error { .. } => (
                        t(lang, StrKey::SettingsRemoteCloudflareNone).to_string(),
                        true,
                    ),
                };
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: public_text,
                    bold: matches!(input.remote_tunnel, RemoteTunnelState::Connected { .. }),
                    muted: public_muted,
                    danger: false,
                    scale: 0.84,
                });
                cy += sub_label_h;

                let has_public_url = match input.remote_tunnel {
                    RemoteTunnelState::Connected { public_url, .. } => !public_url.is_empty(),
                    RemoteTunnelState::Reconnecting {
                        public_url: Some(url),
                        ..
                    } => !url.is_empty(),
                    _ => false,
                };
                let has_active_password = !input.config.remote.password.is_empty();
                let copy_btn_w = ((inner_w - gap) * 0.5).max(0.0);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, copy_btn_w, row_h),
                    label: t(lang, StrKey::SettingsRemoteCopyUrl).to_string(),
                    target: ModalAction::CopyPublicUrl,
                    enabled: has_public_url,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyPublicUrl),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                    checkbox: None,
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + copy_btn_w + gap, cy, copy_btn_w, row_h),
                    label: t(lang, StrKey::SettingsRemoteCopyToken).to_string(),
                    target: ModalAction::CopyRemoteToken,
                    enabled: has_active_password,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyRemoteToken),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                    checkbox: None,
                });
                cy += row_h + gap;
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, inner_w, row_h),
                    label: t(lang, StrKey::SettingsRemoteCopyFixedUrl).to_string(),
                    target: ModalAction::CopyFixedUrl,
                    enabled: has_active_password,
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyFixedUrl),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                    checkbox: None,
                });
                cy += row_h + 8.0;

                // 3. Current Password (Show/Hide + Regenerate)
                let min_pw_str = MIN_REMOTE_PASSWORD_LEN.to_string();
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: tf(
                        lang,
                        StrKey::SettingsRemotePasswordLabel,
                        &[("min", &min_pw_str)],
                    ),
                    bold: false,
                    muted: false,
                    danger: false,
                    scale: 0.84,
                });
                cy += sub_label_h;

                let pw_field_state = fields.remote_password.clone();
                let regen_lbl = t(lang, StrKey::SettingsRemoteRegenerate);
                let rev_lbl = if pw_field_state.reveal_password {
                    t(lang, StrKey::CommonHide)
                } else {
                    t(lang, StrKey::CommonShow)
                };
                let regen_w = measure_button_width_scaled(
                    regen_lbl,
                    false,
                    84.0,
                    (inner_w * 0.34).max(84.0),
                    ui_char_w,
                );
                let rev_w = measure_button_width_scaled(
                    rev_lbl,
                    false,
                    50.0,
                    (inner_w * 0.22).max(50.0),
                    ui_char_w,
                );
                let pw_field_w = (inner_w - rev_w - regen_w - 12.0).max(0.0);
                let rev_act = ModalAction::TogglePasswordReveal;
                let reveal_button = Some(ModalButtonVisual {
                    rect: RectF::new(pad + pw_field_w + 6.0, cy, rev_w, field_h),
                    label: rev_lbl.to_string(),
                    target: rev_act.clone(),
                    enabled: true,
                    active: pw_field_state.reveal_password,
                    hovered: is_modal_hovered(input.hovered_target, &rev_act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
                let pw_err_opt = pw_field_state.error.clone();
                scroll_fields.push(ModalTextFieldVisual {
                    rect: RectF::new(pad, cy, pw_field_w, field_h),
                    field: pw_field_state,
                    focused: fields.focused == Some(SettingsFieldId::RemotePassword),
                    target: ModalAction::FocusSettingsField(SettingsFieldId::RemotePassword),
                    reveal_button,
                });
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad + pw_field_w + 6.0 + rev_w + 6.0, cy, regen_w, field_h),
                    label: regen_lbl.to_string(),
                    target: ModalAction::RegenerateRemotePassword,
                    enabled: true,
                    active: false,
                    hovered: is_modal_hovered(
                        input.hovered_target,
                        &ModalAction::RegenerateRemotePassword,
                    ),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
                cy += field_h + 4.0;
                if let Some(err) = pw_err_opt {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: inner_w,
                        text: err,
                        bold: false,
                        muted: false,
                        danger: true,
                        scale: 0.8,
                    });
                    cy += small_line_h;
                }
                cy += 6.0;

                // 4. Single Remote Access Toggle (starts/stops BOTH local 127.0.0.1 and Cloudflare)
                let toggle = ModalAction::ToggleRemoteEnabled;
                let toggle_lbl = if input.config.remote.enabled {
                    t(lang, StrKey::SettingsRemoteAccessOn)
                } else {
                    t(lang, StrKey::SettingsRemoteAccessOff)
                };
                let show_retry = matches!(
                    input.remote_tunnel,
                    RemoteTunnelState::Reconnecting { .. } | RemoteTunnelState::Error { .. }
                );
                if show_retry {
                    let retry_lbl = t(lang, StrKey::CommonRetry);
                    let retry_w = measure_button_width_scaled(
                        retry_lbl,
                        false,
                        72.0,
                        (inner_w * 0.32).max(72.0),
                        ui_char_w,
                    );
                    let toggle_w = (inner_w - retry_w - gap).max(0.0);
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, toggle_w, row_h),
                        label: toggle_lbl.to_string(),
                        target: toggle.clone(),
                        enabled: true,
                        active: input.config.remote.enabled,
                        hovered: is_modal_hovered(input.hovered_target, &toggle),
                        danger: false,
                        ui_icon: Some(UiIconId::Globe),
                        checkbox: None,
                    });
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad + toggle_w + gap, cy, retry_w, row_h),
                        label: retry_lbl.to_string(),
                        target: ModalAction::RetryRemoteTunnel,
                        enabled: true,
                        active: true,
                        hovered: is_modal_hovered(
                            input.hovered_target,
                            &ModalAction::RetryRemoteTunnel,
                        ),
                        danger: matches!(input.remote_tunnel, RemoteTunnelState::Error { .. }),
                        ui_icon: None,
                        checkbox: None,
                    });
                } else {
                    scroll_buttons.push(ModalButtonVisual {
                        rect: RectF::new(pad, cy, inner_w, row_h),
                        label: toggle_lbl.to_string(),
                        target: toggle.clone(),
                        enabled: true,
                        active: input.config.remote.enabled,
                        hovered: is_modal_hovered(input.hovered_target, &toggle),
                        danger: false,
                        ui_icon: Some(UiIconId::Globe),
                        checkbox: None,
                    });
                }
                cy += row_h + 8.0;

                // 5. Status + Progress Bar directly underneath the Remote Access button
                let (status_text, status_bold, status_muted, status_danger) =
                    match input.remote_tunnel {
                        RemoteTunnelState::Disabled => {
                            if input.config.remote.enabled {
                                (
                                    t(lang, StrKey::SettingsRemoteStatusStarting).to_string(),
                                    true,
                                    false,
                                    false,
                                )
                            } else {
                                (
                                    t(lang, StrKey::SettingsRemoteStatusOff).to_string(),
                                    false,
                                    true,
                                    false,
                                )
                            }
                        }
                        RemoteTunnelState::Connecting {
                            stage,
                            progress_pct,
                            ..
                        } => {
                            let pct_str = progress_pct.to_string();
                            (
                                tf(
                                    lang,
                                    StrKey::SettingsRemoteStatusStage,
                                    &[
                                        ("stage", tunnel_stage_label(*stage, lang)),
                                        ("pct", &pct_str),
                                    ],
                                ),
                                true,
                                false,
                                false,
                            )
                        }
                        RemoteTunnelState::Connected {
                            edge_colo, rtt_ms, ..
                        } => {
                            let mut s = match edge_colo.as_deref().filter(|c| !c.is_empty()) {
                                Some(colo) => tf(
                                    lang,
                                    StrKey::SettingsRemoteStatusConnectedColo,
                                    &[("colo", colo)],
                                ),
                                None => t(lang, StrKey::SettingsRemoteStatusConnected).to_string(),
                            };
                            if let Some(rtt) = rtt_ms {
                                s.push_str(&format!(" \u{00B7} {rtt} ms"));
                            }
                            (s, true, false, false)
                        }
                        RemoteTunnelState::Reconnecting {
                            stage,
                            progress_pct,
                            attempt,
                            ..
                        } => {
                            let attempt_str = attempt.to_string();
                            let pct_str = progress_pct.to_string();
                            (
                                tf(
                                    lang,
                                    StrKey::SettingsRemoteStatusReconnecting,
                                    &[
                                        ("attempt", &attempt_str),
                                        ("stage", tunnel_stage_label(*stage, lang)),
                                        ("pct", &pct_str),
                                    ],
                                ),
                                true,
                                false,
                                false,
                            )
                        }
                        RemoteTunnelState::Error { .. } => (
                            t(lang, StrKey::SettingsRemoteStatusError).to_string(),
                            true,
                            false,
                            true,
                        ),
                    };
                scroll_labels.push(ModalLabelVisual {
                    x: pad,
                    y: cy,
                    max_w: inner_w,
                    text: status_text,
                    bold: status_bold,
                    muted: status_muted,
                    danger: status_danger,
                    scale: 0.82,
                });
                cy += sub_label_h;

                match input.remote_tunnel {
                    RemoteTunnelState::Disabled => {
                        if input.config.remote.enabled {
                            scroll_progress_bars.push(ModalProgressBarVisual {
                                rect: RectF::new(pad, cy, inner_w, 8.0),
                                progress: 0.05,
                                danger: false,
                                active: true,
                            });
                            cy += 8.0 + gap;
                        }
                    }
                    RemoteTunnelState::Connecting { progress_pct, .. } => {
                        scroll_progress_bars.push(ModalProgressBarVisual {
                            rect: RectF::new(pad, cy, inner_w, 8.0),
                            progress: (*progress_pct as f32 / 100.0).clamp(0.0, 1.0),
                            danger: false,
                            active: true,
                        });
                        cy += 8.0 + gap;
                    }
                    RemoteTunnelState::Connected { .. } => {
                        scroll_progress_bars.push(ModalProgressBarVisual {
                            rect: RectF::new(pad, cy, inner_w, 8.0),
                            progress: 1.0,
                            danger: false,
                            active: true,
                        });
                        cy += 8.0 + gap;
                    }
                    RemoteTunnelState::Reconnecting { progress_pct, .. } => {
                        scroll_progress_bars.push(ModalProgressBarVisual {
                            rect: RectF::new(pad, cy, inner_w, 8.0),
                            progress: (*progress_pct as f32 / 100.0).clamp(0.0, 1.0),
                            danger: false,
                            active: true,
                        });
                        cy += 8.0 + gap;
                    }
                    RemoteTunnelState::Error { .. } => {
                        scroll_progress_bars.push(ModalProgressBarVisual {
                            rect: RectF::new(pad, cy, inner_w, 8.0),
                            progress: 1.0,
                            danger: true,
                            active: false,
                        });
                        cy += 8.0 + gap;
                    }
                }

                match input.remote_tunnel {
                    RemoteTunnelState::Reconnecting { last_error, .. } => {
                        scroll_labels.push(ModalLabelVisual {
                            x: pad,
                            y: cy,
                            max_w: inner_w,
                            text: tf(
                                lang,
                                StrKey::CommonErrorWithDetail,
                                &[("detail", last_error)],
                            ),
                            bold: false,
                            muted: false,
                            danger: true,
                            scale: 0.82,
                        });
                        cy += sub_label_h;
                    }
                    RemoteTunnelState::Error {
                        message,
                        retry_in_secs,
                    } => {
                        scroll_labels.push(ModalLabelVisual {
                            x: pad,
                            y: cy,
                            max_w: inner_w,
                            text: tf(lang, StrKey::CommonErrorWithDetail, &[("detail", message)]),
                            bold: false,
                            muted: false,
                            danger: true,
                            scale: 0.82,
                        });
                        cy += sub_label_h;
                        if let Some(secs) = retry_in_secs {
                            let secs_str = secs.to_string();
                            scroll_labels.push(ModalLabelVisual {
                                x: pad,
                                y: cy,
                                max_w: inner_w,
                                text: tf(
                                    lang,
                                    StrKey::SettingsRemoteNextAutoRetry,
                                    &[("secs", &secs_str)],
                                ),
                                bold: false,
                                muted: false,
                                danger: true,
                                scale: 0.80,
                            });
                            cy += small_line_h;
                        }
                    }
                    _ => {}
                }

                // 6. Local Echo Prediction (Mosh) toggle
                cy += 4.0;
                let echo_act = ModalAction::ToggleRemoteLocalEcho;
                let echo_lbl = if input.config.remote.local_echo {
                    t(lang, StrKey::SettingsRemoteLocalEchoOn)
                } else {
                    t(lang, StrKey::SettingsRemoteLocalEchoOff)
                };
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(pad, cy, inner_w, row_h),
                    label: echo_lbl.to_string(),
                    target: echo_act.clone(),
                    enabled: true,
                    active: input.config.remote.local_echo,
                    hovered: is_modal_hovered(input.hovered_target, &echo_act),
                    danger: false,
                    ui_icon: None,
                    checkbox: None,
                });
                cy += row_h + 4.0;
                for line in wrap_modal_text_with_advance(
                    t(lang, StrKey::SettingsRemoteLocalEchoHint),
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
                    rect: RectF::new(0.0, card_y, content_w, cy - card_y),
                    title: Some(t(lang, StrKey::SettingsRemoteAccessCardTitle).to_string()),
                });
                cy += 10.0;

                // Card 2: Tunnel Log (UTC) directly below Remote Access card
                let log_card_y = cy;
                let copy_log_lbl = t(lang, StrKey::SettingsRemoteCopyLog);
                let copy_log_w = measure_button_width_scaled(
                    copy_log_lbl,
                    true,
                    82.0,
                    (inner_w * 0.45).max(82.0).min(inner_w),
                    ui_char_w,
                );
                let copy_log_h = (ui.btn_h - 6.0).max(20.0);
                scroll_buttons.push(ModalButtonVisual {
                    rect: RectF::new(
                        pad + (inner_w - copy_log_w).max(0.0),
                        log_card_y + 4.0,
                        copy_log_w,
                        copy_log_h,
                    ),
                    label: copy_log_lbl.to_string(),
                    target: ModalAction::CopyTunnelLog,
                    enabled: !input.remote_tunnel_logs.is_empty(),
                    active: false,
                    hovered: is_modal_hovered(input.hovered_target, &ModalAction::CopyTunnelLog),
                    danger: false,
                    ui_icon: Some(UiIconId::Copy),
                    checkbox: None,
                });
                cy += (copy_log_h + 8.0).max(card_header_h + 4.0);

                if input.remote_tunnel_logs.is_empty() {
                    scroll_labels.push(ModalLabelVisual {
                        x: pad,
                        y: cy,
                        max_w: inner_w,
                        text: t(lang, StrKey::SettingsRemoteNoTunnelEvents).to_string(),
                        bold: false,
                        muted: true,
                        danger: false,
                        scale: 0.80,
                    });
                    cy += sub_label_h;
                } else {
                    let start = input
                        .remote_tunnel_logs
                        .len()
                        .saturating_sub(MAX_VISIBLE_TUNNEL_LOG_LINES);
                    for entry in &input.remote_tunnel_logs[start..] {
                        let (bold, muted, danger) = match entry.level {
                            TunnelLogLevel::Info => (false, true, false),
                            TunnelLogLevel::Warn => (true, false, false),
                            TunnelLogLevel::Error => (false, false, true),
                        };
                        scroll_labels.push(ModalLabelVisual {
                            x: pad,
                            y: cy,
                            max_w: inner_w,
                            text: format_tunnel_log_entry(entry),
                            bold,
                            muted,
                            danger,
                            scale: 0.78,
                        });
                        cy += small_line_h;
                    }
                }
                cy += pad - 2.0;

                scroll_cards.push(ModalSectionCard {
                    rect: RectF::new(0.0, log_card_y, content_w, cy - log_card_y),
                    title: Some(t(lang, StrKey::SettingsRemoteTunnelLogTitle).to_string()),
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
            ModalAction::TogglePasswordReveal => {
                if let Some(ActiveModal::Settings { fields, .. }) = view.overlays.open_modal_mut() {
                    fields.remote_password.toggle_reveal();
                    view.mark_dirty();
                }
                true
            }
            ModalAction::ToggleRemoteEnabled => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    if view.local_config.remote.enabled {
                        view.prepare_config_commit(
                            &[ConfigPatch::RemoteEnabled(false)],
                            ConfigCommitPostAction::None,
                            eff,
                        );
                    } else {
                        let pending_pw =
                            if let ActiveModal::Settings { fields, .. } = view.overlays.modal() {
                                fields.remote_password.text.clone()
                            } else {
                                view.local_config.remote.password.clone()
                            };
                        if pending_pw.is_empty() {
                            match generate_remote_password() {
                                Ok(new_pw) => {
                                    let patches = [
                                        ConfigPatch::RemotePassword(new_pw.clone()),
                                        ConfigPatch::RemoteEnabled(true),
                                    ];
                                    view.prepare_config_commit(
                                        &patches,
                                        ConfigCommitPostAction::SetPasswordFieldAndNotice {
                                            password: new_pw,
                                            notice: StrKey::RuntimeRemoteEnabledGeneratedPw,
                                        },
                                        eff,
                                    );
                                }
                                Err(e) => {
                                    let err_str = e.to_string();
                                    set_settings_notice(
                                        view,
                                        tf(
                                            lang,
                                            StrKey::RuntimeFailedGeneratePassword,
                                            &[("detail", err_str.as_str())],
                                        ),
                                    );
                                }
                            }
                        } else if pending_pw.chars().count() < MIN_REMOTE_PASSWORD_LEN {
                            let min_str = MIN_REMOTE_PASSWORD_LEN.to_string();
                            if let Some(ActiveModal::Settings { fields, .. }) = view.overlays.open_modal_mut() {
                                fields.remote_password.set_error(Some(tf(
                                    lang,
                                    StrKey::ValidationPasswordMinOnly,
                                    &[("min", min_str.as_str())],
                                )));
                            }
                            set_settings_notice(
                                view,
                                tf(
                                    lang,
                                    StrKey::RuntimeRemotePasswordTooShort,
                                    &[("min", min_str.as_str())],
                                ),
                            );
                        } else {
                            let mut patches = Vec::new();
                            if pending_pw != view.local_config.remote.password {
                                patches.push(ConfigPatch::RemotePassword(pending_pw));
                            }
                            patches.push(ConfigPatch::RemoteEnabled(true));
                            view.prepare_config_commit(
                                &patches,
                                ConfigCommitPostAction::None,
                                eff,
                            );
                        }
                    }
                }
                true
            }
            ModalAction::ToggleRemoteLocalEcho => {
                let next = !view.local_config.remote.local_echo;
                view.prepare_config_commit(
                    &[ConfigPatch::RemoteLocalEcho(next)],
                    ConfigCommitPostAction::None,
                    eff,
                );
                true
            }
            ModalAction::OpenRemoteLoginFromSettings => {
                eff.merge(view.open_remote_login(RemoteLoginReturn::SettingsRemote, false));
                true
            }
            ModalAction::CopyPublicUrl => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    let public_url = match &view.remote_tunnel {
                        RemoteTunnelState::Connected { public_url, .. }
                            if !public_url.is_empty() =>
                        {
                            Some(public_url.clone())
                        }
                        RemoteTunnelState::Reconnecting {
                            public_url: Some(url),
                            ..
                        } if !url.is_empty() => Some(url.clone()),
                        _ => None,
                    };
                    let Some(public_url) = public_url else {
                        set_settings_notice(view, t(lang, StrKey::RuntimeTunnelUrlNotReady));
                        return true;
                    };
                    let active_pw = view.local_config.remote.password.clone();
                    if active_pw.is_empty() {
                        set_settings_notice(view, t(lang, StrKey::RuntimeRemotePasswordEmpty));
                        return true;
                    }
                    let has_unsaved_draft = matches!(
                        view.overlays.modal(),
                        ActiveModal::Settings { fields, .. }
                            if fields.remote_password.text != active_pw
                    );
                    let formatted = format_remote_url_with_token(&public_url, &active_pw);
                    eff.actions.push(ClientAction::CopyClipboard(formatted));
                    set_settings_notice(
                        view,
                        t(
                            lang,
                            if has_unsaved_draft {
                                StrKey::RuntimeCopiedPublicUrlUnsaved
                            } else {
                                StrKey::RuntimeCopiedPublicUrl
                            },
                        ),
                    );
                }
                true
            }
            ModalAction::CopyRemoteToken => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    let active_pw = view.local_config.remote.password.clone();
                    if active_pw.is_empty() {
                        set_settings_notice(view, t(lang, StrKey::RuntimeRemotePasswordEmpty));
                        return true;
                    }
                    let has_unsaved_draft = matches!(
                        view.overlays.modal(),
                        ActiveModal::Settings { fields, .. }
                            if fields.remote_password.text != active_pw
                    );
                    eff.actions.push(ClientAction::CopyClipboard(active_pw));
                    set_settings_notice(
                        view,
                        t(
                            lang,
                            if has_unsaved_draft {
                                StrKey::RuntimeCopiedTokenUnsaved
                            } else {
                                StrKey::RuntimeCopiedToken
                            },
                        ),
                    );
                }
                true
            }
            ModalAction::CopyFixedUrl => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    if view.local_config.remote.password.is_empty() {
                        set_settings_notice(view, t(lang, StrKey::RuntimeRemotePasswordEmpty));
                        return true;
                    }
                    eff.runtime_ops.push(crate::view_input::RuntimeOp::CopyFixedUrl {
                        state_dir: view.state_dir().to_path_buf(),
                    });
                }
                true
            }
            ModalAction::RegenerateRemotePassword => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    match generate_remote_password() {
                        Ok(new_pw) => {
                            let patches = [ConfigPatch::RemotePassword(new_pw.clone())];
                            view.prepare_config_commit(
                                &patches,
                                ConfigCommitPostAction::SetPasswordFieldAndNotice {
                                    password: new_pw,
                                    notice: StrKey::RuntimeRegeneratedPassword,
                                },
                                eff,
                            );
                        }
                        Err(e) => {
                            let err_str = e.to_string();
                            set_settings_notice(
                                view,
                                tf(
                                    lang,
                                    StrKey::RuntimeFailedGeneratePassword,
                                    &[("detail", err_str.as_str())],
                                ),
                            );
                        }
                    }
                }
                true
            }
            ModalAction::RetryRemoteTunnel => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    if let Ok(f) = WireFrame::client_control(&ClientControl::RetryRemoteTunnel) {
                        eff.outbound.push(f);
                    }
                    set_settings_notice(view, t(lang, StrKey::RuntimeRetryingTunnel));
                }
                true
            }
            ModalAction::CopyTunnelLog => {
                if !view.is_remote {
                    let lang = view.resolved_language();
                    if view.remote_tunnel_logs.is_empty() {
                        set_settings_notice(view, t(lang, StrKey::RuntimeNoTunnelLogs));
                    } else {
                        let formatted = view
                            .remote_tunnel_logs
                            .iter()
                            .map(format_tunnel_log_entry)
                            .collect::<Vec<_>>()
                            .join("
");
                        let count_str = view.remote_tunnel_logs.len().to_string();
                        eff.actions.push(ClientAction::CopyClipboard(formatted));
                        set_settings_notice(
                            view,
                            tf(
                                lang,
                                StrKey::RuntimeCopiedTunnelLogs,
                                &[("count", count_str.as_str())],
                            ),
                        );
                    }
                }
                true
            }
            ModalAction::FitRemotePty => {
                view.replace_active_modal(ActiveModal::None, eff);
                eff.outbound.extend(view.manual_fit());
                true
            }
            ModalAction::OpenConfigFile => {
                eff.actions.push(ClientAction::OpenConfigFile(
                    view.config_path()
                        .map(std::path::Path::to_path_buf)
                        .unwrap_or_default(),
                ));
                true
            }
            ModalAction::RequestStopServer => {
                if !view.is_remote
                    && let Some(ActiveModal::Settings {
                        confirm_stop_server,
                        ..
                    }) = view.overlays.open_modal_mut()
                {
                    *confirm_stop_server = true;
                    view.mark_dirty();
                }
                true
            }
            ModalAction::ConfirmStopServer => {
                if !view.is_remote {
                    view.replace_active_modal(ActiveModal::None, eff);
                    eff.runtime_ops.push(crate::view_input::RuntimeOp::ShutdownServer);
                }
                true
            }
            ModalAction::CancelStopServer => {
                if let Some(ActiveModal::Settings {
                    confirm_stop_server,
                    ..
                }) = view.overlays.open_modal_mut()
                {
                    *confirm_stop_server = false;
                    view.mark_dirty();
                }
                true
            }
            _ => false,
        }
    }
}
