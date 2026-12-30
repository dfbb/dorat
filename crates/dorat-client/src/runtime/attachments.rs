use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use dorat_core::attachment::{
    AttachmentStore, MAX_ATTACHMENT_BATCH_BYTES, MAX_ATTACHMENT_BYTES, MAX_CLIPBOARD_RAW_BYTES,
    MAX_DROP_BATCH_FILES, decode_dib_to_rgba, detect_image_format, encode_rgba_to_png,
    escape_path_for_flavor, join_escaped_paths_for_flavor,
};
use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::protocol::WireFrame;
use tokio::sync::{mpsc, watch};

use crate::session_view::ViewEffects;
use crate::view_input::AttachmentPayload;

use super::{AttachmentJob, ClientAction, RuntimeShared};

fn format_attachment_size_limit(limit_bytes: usize) -> String {
    if limit_bytes >= 1024 * 1024 && limit_bytes.is_multiple_of(1024 * 1024) {
        format!("{} MiB", limit_bytes / (1024 * 1024))
    } else if limit_bytes >= 1024 {
        format!("{} KiB", limit_bytes / 1024)
    } else {
        format!("{limit_bytes} B")
    }
}

pub(super) async fn run_attachment_worker_loop(
    mut attachment_rx: mpsc::UnboundedReceiver<AttachmentJob>,
    shared: Arc<RuntimeShared>,
    outbound_tx: mpsc::UnboundedSender<WireFrame>,
    attachment_dir_override: Arc<Mutex<Option<PathBuf>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        let job = tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    return;
                }
                continue;
            }
            maybe = attachment_rx.recv() => match maybe {
                Some(j) => j,
                None => return,
            },
        };

        let AttachmentJob {
            tab_id,
            conn_gen,
            payload,
        } = job;

        let (still_valid, is_remote, max_attachment_bytes, lang, shell_flavor) = {
            let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
            let ok = view.connection_gen() == conn_gen
                && view.viewed_tab_id.as_deref() == Some(tab_id.as_str())
                && !view.is_blocking_terminal_input();
            (
                ok,
                view.is_remote,
                view.max_attachment_bytes,
                view.resolved_language(),
                view.shell_flavor_for_tab(&tab_id),
            )
        };
        if !still_valid {
            continue;
        }

        let dir_override = attachment_dir_override
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let show_err = |shared: &Arc<RuntimeShared>, msg: String| {
            let actions = shared.with_view_mut(|view| {
                if view.connection_gen() != conn_gen
                    || view.viewed_tab_id.as_deref() != Some(tab_id.as_str())
                {
                    return Vec::new();
                }
                let mut eff = ViewEffects::default();
                view.show_attachment_error(msg, &mut eff);
                eff.actions
            });
            if !actions.is_empty() {
                shared.push_actions(actions);
                shared.push_action(ClientAction::Redraw);
                shared.wake();
            }
        };

        if !is_remote {
            // LOCAL MODE: drop escapes local paths directly; image/DIB paste saves to AttachmentStore.
            match payload {
                AttachmentPayload::DroppedFiles { paths } => {
                    let strs: Vec<String> = paths
                        .into_iter()
                        .take(MAX_DROP_BATCH_FILES)
                        .map(|p| p.to_string_lossy().into_owned())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if strs.is_empty() {
                        continue;
                    }
                    let joined = match join_escaped_paths_for_flavor(&strs, shell_flavor) {
                        Ok(s) => s,
                        Err(_) => {
                            show_err(
                                &shared,
                                t(lang, StrKey::AttachmentUnsafeShellPath).to_string(),
                            );
                            continue;
                        }
                    };
                    let frame = shared.with_view_mut(|view| {
                        if view.connection_gen() != conn_gen {
                            return None;
                        }
                        view.encode_paste_for_tab(&tab_id, &joined)
                    });
                    if let Some(f) = frame {
                        let _ = outbound_tx.send(f);
                        shared.push_action(ClientAction::Redraw);
                        shared.wake();
                    }
                }
                AttachmentPayload::PastedImage {
                    raw_image_bytes,
                    filename_hint: _,
                } => {
                    if raw_image_bytes.len() > MAX_ATTACHMENT_BYTES {
                        let limit = format_attachment_size_limit(MAX_ATTACHMENT_BYTES);
                        show_err(
                            &shared,
                            tf(lang, StrKey::AttachmentTooLarge, &[("limit", limit.as_str())]),
                        );
                        continue;
                    }
                    if detect_image_format(&raw_image_bytes).is_none() {
                        show_err(
                            &shared,
                            t(lang, StrKey::AttachmentUnsupportedType).to_string(),
                        );
                        continue;
                    }
                    let save_res = tokio::task::spawn_blocking(move || {
                        let store = match dir_override {
                            Some(dir) => AttachmentStore::new(dir),
                            None => AttachmentStore::with_default_dir(),
                        }
                        .map_err(|e| e.to_string())?;
                        store
                            .save_validated_image(&raw_image_bytes)
                            .map_err(|e| e.to_string())
                    })
                    .await;
                    match save_res {
                        Ok(Ok(saved)) => {
                            let escaped = match escape_path_for_flavor(
                                &saved.path.to_string_lossy(),
                                shell_flavor,
                            ) {
                                Ok(s) => s,
                                Err(_) => {
                                    show_err(
                                        &shared,
                                        t(lang, StrKey::AttachmentUnsafeShellPath).to_string(),
                                    );
                                    continue;
                                }
                            };
                            let frame = shared.with_view_mut(|view| {
                                if view.connection_gen() != conn_gen {
                                    return None;
                                }
                                view.encode_paste_for_tab(&tab_id, &escaped)
                            });
                            if let Some(f) = frame {
                                let _ = outbound_tx.send(f);
                                shared.push_action(ClientAction::Redraw);
                                shared.wake();
                            }
                        }
                        Ok(Err(reason)) => {
                            show_err(
                                &shared,
                                tf(
                                    lang,
                                    StrKey::AttachmentLocalSaveFailed,
                                    &[("reason", reason.as_str())],
                                ),
                            );
                        }
                        Err(e) => {
                            let reason = e.to_string();
                            show_err(
                                &shared,
                                tf(
                                    lang,
                                    StrKey::AttachmentLocalSaveFailed,
                                    &[("reason", reason.as_str())],
                                ),
                            );
                        }
                    }
                }
                AttachmentPayload::PastedDib { dib_bytes } => {
                    if dib_bytes.len() > MAX_CLIPBOARD_RAW_BYTES {
                        let limit = format_attachment_size_limit(MAX_ATTACHMENT_BYTES);
                        show_err(
                            &shared,
                            tf(lang, StrKey::AttachmentTooLarge, &[("limit", limit.as_str())]),
                        );
                        continue;
                    }
                    let save_res = tokio::task::spawn_blocking(move || -> Result<PathBuf, (bool, String)> {
                        let (w, h, rgba) = decode_dib_to_rgba(&dib_bytes)
                            .map_err(|e| (true, e.to_string()))?;
                        let png = encode_rgba_to_png(w, h, &rgba)
                            .map_err(|e| (true, e.to_string()))?;
                        if png.len() > MAX_ATTACHMENT_BYTES {
                            return Err((false, "too_large".to_string()));
                        }
                        let store = match dir_override {
                            Some(dir) => AttachmentStore::new(dir),
                            None => AttachmentStore::with_default_dir(),
                        }
                        .map_err(|e| (false, e.to_string()))?;
                        store
                            .save_validated_image(&png)
                            .map(|s| s.path)
                            .map_err(|e| (false, e.to_string()))
                    })
                    .await;
                    match save_res {
                        Ok(Ok(path)) => {
                            let escaped = match escape_path_for_flavor(
                                &path.to_string_lossy(),
                                shell_flavor,
                            ) {
                                Ok(s) => s,
                                Err(_) => {
                                    show_err(
                                        &shared,
                                        t(lang, StrKey::AttachmentUnsafeShellPath).to_string(),
                                    );
                                    continue;
                                }
                            };
                            let frame = shared.with_view_mut(|view| {
                                if view.connection_gen() != conn_gen {
                                    return None;
                                }
                                view.encode_paste_for_tab(&tab_id, &escaped)
                            });
                            if let Some(f) = frame {
                                let _ = outbound_tx.send(f);
                                shared.push_action(ClientAction::Redraw);
                                shared.wake();
                            }
                        }
                        Ok(Err((is_decode, reason))) => {
                            if is_decode {
                                show_err(
                                    &shared,
                                    t(lang, StrKey::AttachmentClipboardDecodeFailed).to_string(),
                                );
                            } else if reason == "too_large" {
                                let limit = format_attachment_size_limit(MAX_ATTACHMENT_BYTES);
                                show_err(
                                    &shared,
                                    tf(
                                        lang,
                                        StrKey::AttachmentTooLarge,
                                        &[("limit", limit.as_str())],
                                    ),
                                );
                            } else {
                                show_err(
                                    &shared,
                                    tf(
                                        lang,
                                        StrKey::AttachmentLocalSaveFailed,
                                        &[("reason", reason.as_str())],
                                    ),
                                );
                            }
                        }
                        Err(_) => {
                            show_err(
                                &shared,
                                t(lang, StrKey::AttachmentClipboardDecodeFailed).to_string(),
                            );
                        }
                    }
                }
            }
            continue;
        }

        // REMOTE MODE: strictly verify server capability and upload images via 0x07.
        // NEVER fall back to inserting local file paths into remote PTY!
        let Some(limit) = max_attachment_bytes.filter(|&n| n > 0) else {
            show_err(
                &shared,
                t(lang, StrKey::AttachmentServerUnsupported).to_string(),
            );
            continue;
        };
        let effective_limit = limit.min(MAX_ATTACHMENT_BYTES);

        match payload {
            AttachmentPayload::DroppedFiles { paths } => {
                let capped: Vec<PathBuf> = paths.into_iter().take(MAX_DROP_BATCH_FILES).collect();
                let read_res = tokio::task::spawn_blocking(move || {
                    let mut valid: Vec<(String, Vec<u8>)> = Vec::new();
                    let mut batch_bytes: usize = 0;
                    let mut first_err: Option<(&'static str, String)> = None;
                    for path in capped {
                        let meta = match std::fs::metadata(&path) {
                            Ok(m) => m,
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(("io", e.to_string()));
                                }
                                continue;
                            }
                        };
                        if !meta.is_file() {
                            if first_err.is_none() {
                                first_err = Some(("unsupported", String::new()));
                            }
                            continue;
                        }
                        if meta.len() > effective_limit as u64 {
                            if first_err.is_none() {
                                first_err = Some(("too_large", String::new()));
                            }
                            continue;
                        }
                        let bytes = match std::fs::read(&path) {
                            Ok(b) => b,
                            Err(e) => {
                                if first_err.is_none() {
                                    first_err = Some(("io", e.to_string()));
                                }
                                continue;
                            }
                        };
                        if bytes.len() > effective_limit {
                            if first_err.is_none() {
                                first_err = Some(("too_large", String::new()));
                            }
                            continue;
                        }
                        let Some(fmt) = detect_image_format(&bytes) else {
                            if first_err.is_none() {
                                first_err = Some(("unsupported", String::new()));
                            }
                            continue;
                        };
                        // Audit P2-02: cap cumulative batch size within server paste dir budget
                        // so earlier uploaded files in the same batch are never pruned before paste.
                        if batch_bytes.saturating_add(bytes.len()) > MAX_ATTACHMENT_BATCH_BYTES {
                            if first_err.is_none() {
                                first_err = Some(("batch_too_large", String::new()));
                            }
                            continue;
                        }
                        let hint = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("image.{}", fmt.extension()));
                        batch_bytes = batch_bytes.saturating_add(bytes.len());
                        valid.push((hint, bytes));
                    }
                    (valid, first_err)
                })
                .await;

                let Ok((valid, first_err)) = read_res else {
                    continue;
                };
                let formatted_err = first_err.map(|(kind, detail)| match kind {
                    "too_large" => {
                        let lim = format_attachment_size_limit(effective_limit);
                        tf(lang, StrKey::AttachmentTooLarge, &[("limit", lim.as_str())])
                    }
                    "batch_too_large" => {
                        let lim = format_attachment_size_limit(MAX_ATTACHMENT_BATCH_BYTES);
                        tf(lang, StrKey::AttachmentTooLarge, &[("limit", lim.as_str())])
                    }
                    "unsupported" => t(lang, StrKey::AttachmentUnsupportedType).to_string(),
                    _ => tf(
                        lang,
                        StrKey::AttachmentUploadFailed,
                        &[("reason", detail.as_str())],
                    ),
                });
                if valid.is_empty() {
                    if let Some(msg) = formatted_err {
                        show_err(&shared, msg);
                    }
                    continue;
                }
                // Audit P2-03 + P2-04: verify connection generation & target tab after blocking
                // file reads, and attach `formatted_err` to the batch so successful paths paste
                // FIRST before any notice modal opens.
                let maybe_req_ids = shared.with_view_mut(|view| {
                    if view.connection_gen() != conn_gen
                        || view.viewed_tab_id.as_deref() != Some(tab_id.as_str())
                        || view.is_blocking_terminal_input()
                    {
                        return None;
                    }
                    let (_batch_id, req_ids) = view.register_attachment_batch_with_error(
                        tab_id.clone(),
                        valid.len(),
                        formatted_err,
                    );
                    Some(req_ids)
                });
                if let Some(req_ids) = maybe_req_ids {
                    for (req_id, (hint, bytes)) in req_ids.into_iter().zip(valid) {
                        let _ = outbound_tx.send(WireFrame::AttachmentUpload {
                            request_id: req_id,
                            tab_id: tab_id.clone(),
                            filename_hint: hint,
                            data: Bytes::from(bytes),
                        });
                    }
                }
            }
            AttachmentPayload::PastedImage {
                raw_image_bytes,
                filename_hint,
            } => {
                if raw_image_bytes.len() > effective_limit {
                    let lim = format_attachment_size_limit(effective_limit);
                    show_err(
                        &shared,
                        tf(lang, StrKey::AttachmentTooLarge, &[("limit", lim.as_str())]),
                    );
                    continue;
                }
                let Some(fmt) = detect_image_format(&raw_image_bytes) else {
                    show_err(
                        &shared,
                        t(lang, StrKey::AttachmentUnsupportedType).to_string(),
                    );
                    continue;
                };
                let hint = if filename_hint.trim().is_empty() {
                    format!("clipboard.{}", fmt.extension())
                } else {
                    filename_hint
                };
                let maybe_req_id = shared.with_view_mut(|view| {
                    if view.connection_gen() != conn_gen
                        || view.viewed_tab_id.as_deref() != Some(tab_id.as_str())
                        || view.is_blocking_terminal_input()
                    {
                        return None;
                    }
                    let (_batch_id, req_ids) = view.register_attachment_batch(tab_id.clone(), 1);
                    req_ids.into_iter().next()
                });
                if let Some(req_id) = maybe_req_id {
                    let _ = outbound_tx.send(WireFrame::AttachmentUpload {
                        request_id: req_id,
                        tab_id,
                        filename_hint: hint,
                        data: Bytes::from(raw_image_bytes),
                    });
                }
            }
            AttachmentPayload::PastedDib { dib_bytes } => {
                if dib_bytes.len() > MAX_CLIPBOARD_RAW_BYTES {
                    let lim = format_attachment_size_limit(effective_limit);
                    show_err(
                        &shared,
                        tf(lang, StrKey::AttachmentTooLarge, &[("limit", lim.as_str())]),
                    );
                    continue;
                }
                let enc_res = tokio::task::spawn_blocking(move || {
                    let (w, h, rgba) = decode_dib_to_rgba(&dib_bytes)?;
                    encode_rgba_to_png(w, h, &rgba)
                })
                .await;
                match enc_res {
                    Ok(Ok(png)) => {
                        if png.len() > effective_limit {
                            let lim = format_attachment_size_limit(effective_limit);
                            show_err(
                                &shared,
                                tf(lang, StrKey::AttachmentTooLarge, &[("limit", lim.as_str())]),
                            );
                            continue;
                        }
                        let maybe_req_id = shared.with_view_mut(|view| {
                            if view.connection_gen() != conn_gen
                                || view.viewed_tab_id.as_deref() != Some(tab_id.as_str())
                                || view.is_blocking_terminal_input()
                            {
                                return None;
                            }
                            let (_batch_id, req_ids) =
                                view.register_attachment_batch(tab_id.clone(), 1);
                            req_ids.into_iter().next()
                        });
                        if let Some(req_id) = maybe_req_id {
                            let _ = outbound_tx.send(WireFrame::AttachmentUpload {
                                request_id: req_id,
                                tab_id,
                                filename_hint: "clipboard.png".to_string(),
                                data: Bytes::from(png),
                            });
                        }
                    }
                    _ => {
                        show_err(
                            &shared,
                            t(lang, StrKey::AttachmentClipboardDecodeFailed).to_string(),
                        );
                    }
                }
            }
        }
    }
}
