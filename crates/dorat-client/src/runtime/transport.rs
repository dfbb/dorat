use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::i18n::{Language, StrKey, t, tf};
use dorat_core::protocol::{ClientControl, MAX_WIRE_BATCH_FRAMES, WireFrame};
use dorat_core::workspace::TabId;
use tokio::sync::{mpsc, watch};

use crate::modals::RemoteStopReason;
use crate::session_view::{ClientViewError, ViewEffects};
use crate::transport::{
    ClientTransport, Endpoint, ReconnectPolicy, TransportError, TransportReceiver,
};

use super::{
    ClientAction, OUTBOUND_COALESCE_MAX_BYTES, REMOTE_INITIAL_CONNECT_TIMEOUT,
    REMOTE_RTT_POLL_INTERVAL, RuntimeShared, TransportCommand, run_runtime_ops,
};

/// Coalesces consecutive queued `WireFrame::PtyInput` frames for the same `tab_id` up to
/// 16 KiB per frame while preserving strict FIFO ordering relative to control frames and
/// respecting `MAX_WIRE_BATCH_FRAMES`.
pub fn coalesce_outbound_frames(
    first: WireFrame,
    rx: &mut mpsc::UnboundedReceiver<WireFrame>,
) -> Vec<WireFrame> {
    let mut frames = Vec::with_capacity(8);
    let mut pending_input: Option<(TabId, Vec<u8>)> = None;

    let push_frame = |frame: WireFrame,
                      frames: &mut Vec<WireFrame>,
                      pending_input: &mut Option<(TabId, Vec<u8>)>| {
        match frame {
            WireFrame::PtyInput { tab_id, data } => {
                if let Some((cur_id, cur_buf)) = pending_input.as_mut()
                    && *cur_id == tab_id
                    && cur_buf.len().saturating_add(data.len()) <= OUTBOUND_COALESCE_MAX_BYTES
                {
                    cur_buf.extend_from_slice(&data);
                    return;
                }
                if let Some((prev_id, prev_buf)) = pending_input.take() {
                    frames.push(WireFrame::PtyInput {
                        tab_id: prev_id,
                        data: Bytes::from(prev_buf),
                    });
                }
                if data.len() >= OUTBOUND_COALESCE_MAX_BYTES {
                    frames.push(WireFrame::PtyInput { tab_id, data });
                } else {
                    *pending_input = Some((tab_id, data.to_vec()));
                }
            }
            other => {
                if let Some((prev_id, prev_buf)) = pending_input.take() {
                    frames.push(WireFrame::PtyInput {
                        tab_id: prev_id,
                        data: Bytes::from(prev_buf),
                    });
                }
                frames.push(other);
            }
        }
    };

    push_frame(first, &mut frames, &mut pending_input);
    while frames.len() + usize::from(pending_input.is_some()) < MAX_WIRE_BATCH_FRAMES {
        match rx.try_recv() {
            Ok(next) => push_frame(next, &mut frames, &mut pending_input),
            Err(_) => break,
        }
    }
    if let Some((prev_id, prev_buf)) = pending_input.take() {
        frames.push(WireFrame::PtyInput {
            tab_id: prev_id,
            data: Bytes::from(prev_buf),
        });
    }
    frames
}

/// Partitions coalesced outbound frames so every [`WireFrame::AttachmentUpload`] is isolated as
/// a standalone single-frame slice `(true, &[frame])` sent with `allow_compression = false` and
/// zero batching, while surrounding frames stay grouped as `(false, slice)`.
pub fn partition_outbound_for_send(frames: &[WireFrame]) -> Vec<(bool, &[WireFrame])> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < frames.len() {
        if matches!(frames[i], WireFrame::AttachmentUpload { .. }) {
            if start < i {
                out.push((false, &frames[start..i]));
            }
            out.push((true, &frames[i..=i]));
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < frames.len() {
        out.push((false, &frames[start..]));
    }
    out
}

async fn recv_next_batch(
    mut rx: TransportReceiver,
) -> (TransportReceiver, Result<Vec<WireFrame>, TransportError>) {
    let res = rx.recv_batch().await;
    (rx, res)
}

fn classify_remote_connect_error(err: &TransportError, lang: Language) -> (String, String, bool) {
    match err {
        TransportError::HttpStatus { status, detail } => match *status {
            401 => (
                t(lang, StrKey::RemoteErrAuth401).to_string(),
                detail.clone(),
                false,
            ),
            403 => (
                t(lang, StrKey::RemoteErrForbidden403).to_string(),
                detail.clone(),
                false,
            ),
            404 => (
                t(lang, StrKey::RemoteErrNotFound404).to_string(),
                detail.clone(),
                false,
            ),
            429 => (
                t(lang, StrKey::RemoteErrRateLimited429).to_string(),
                detail.clone(),
                false,
            ),
            code => {
                let code_str = code.to_string();
                (
                    tf(
                        lang,
                        StrKey::RemoteErrHttpStatus,
                        &[("status", code_str.as_str())],
                    ),
                    detail.clone(),
                    code >= 500,
                )
            }
        },
        other => {
            let detail = other.to_string();
            (
                tf(
                    lang,
                    StrKey::RemoteErrConnectionFailed,
                    &[("detail", detail.as_str())],
                ),
                String::new(),
                true,
            )
        }
    }
}

fn fail_remote_timeout(shared: &Arc<RuntimeShared>) {
    let secs_str = REMOTE_INITIAL_CONNECT_TIMEOUT.as_secs().to_string();
    shared.with_view_mut(|view| {
        let lang = view.resolved_language();
        let summary = tf(
            lang,
            StrKey::RemoteErrTimeout,
            &[("secs", secs_str.as_str())],
        );
        view.set_remote_connect_failed(summary, String::new(), true);
    });
    shared.push_action(ClientAction::Redraw);
    shared.wake();
}

fn apply_transport_cmd(
    cmd: TransportCommand,
    endpoint: &mut Endpoint,
    parked: &mut bool,
    remote_login_mode: &mut bool,
    initial_deadline: &mut Option<tokio::time::Instant>,
    attempt: &mut u32,
) {
    match cmd {
        TransportCommand::CancelRemote | TransportCommand::ParkRemote => {
            *parked = true;
            *initial_deadline = None;
        }
        TransportCommand::SwitchToLocal { endpoint: new_ep } => {
            *endpoint = new_ep;
            *parked = false;
            *remote_login_mode = false;
            *initial_deadline = None;
            *attempt = 0;
        }
        TransportCommand::SwitchToRemote { endpoint: new_ep } => {
            *endpoint = new_ep;
            *parked = false;
            *remote_login_mode = true;
            *initial_deadline = Some(tokio::time::Instant::now() + REMOTE_INITIAL_CONNECT_TIMEOUT);
            *attempt = 0;
        }
        TransportCommand::RetryRemote => {
            *parked = false;
            *remote_login_mode = true;
            *initial_deadline = Some(tokio::time::Instant::now() + REMOTE_INITIAL_CONNECT_TIMEOUT);
            *attempt = 0;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_transport_loop(
    mut endpoint: Endpoint,
    initial_remote_login_mode: bool,
    shared: Arc<RuntimeShared>,
    config_path: PathBuf,
    state_dir: PathBuf,
    outbound_tx: mpsc::UnboundedSender<WireFrame>,
    cmd_tx: mpsc::UnboundedSender<TransportCommand>,
    mut outbound_rx: mpsc::UnboundedReceiver<WireFrame>,
    mut cmd_rx: mpsc::UnboundedReceiver<TransportCommand>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut parked = false;
    let mut remote_login_mode = initial_remote_login_mode;
    let mut initial_deadline: Option<tokio::time::Instant> = if remote_login_mode {
        Some(tokio::time::Instant::now() + REMOTE_INITIAL_CONNECT_TIMEOUT)
    } else {
        None
    };
    let mut attempt: u32 = 0;
    let mut ping_nonce: u64 = 0;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            apply_transport_cmd(
                cmd,
                &mut endpoint,
                &mut parked,
                &mut remote_login_mode,
                &mut initial_deadline,
                &mut attempt,
            );
        }

        if parked {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => {
                            apply_transport_cmd(
                                cmd,
                                &mut endpoint,
                                &mut parked,
                                &mut remote_login_mode,
                                &mut initial_deadline,
                                &mut attempt,
                            );
                        }
                        None => break,
                    }
                }
            }
            continue;
        }

        let policy = if endpoint.is_remote() {
            ReconnectPolicy::default()
        } else {
            ReconnectPolicy {
                initial_delay: Duration::from_millis(25),
                max_delay: Duration::from_secs(2),
                max_attempts: None,
            }
        };

        let initial_phase = remote_login_mode && {
            let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
            !view.initial_remote_login_completed()
        };
        if initial_phase && initial_deadline.is_none() {
            initial_deadline = Some(tokio::time::Instant::now() + REMOTE_INITIAL_CONNECT_TIMEOUT);
        }

        enum DialOutcome {
            Connected(ClientTransport),
            Failed(TransportError),
            TimedOut,
            Cmd(Option<TransportCommand>),
            Shutdown,
            ShutdownSpurious,
        }

        let stage_shared = Arc::clone(&shared);
        let dial_outcome = {
            let dial_fut = ClientTransport::connect_with_stage(&endpoint, move |stage| {
                if initial_phase {
                    let dirtied = stage_shared.with_view_mut(|view| {
                        let before = view.dirty_gen();
                        view.set_remote_connect_stage(stage);
                        view.dirty_gen() != before
                    });
                    if dirtied {
                        stage_shared.push_action(ClientAction::Redraw);
                        stage_shared.wake();
                    }
                }
            });
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        DialOutcome::Shutdown
                    } else {
                        DialOutcome::ShutdownSpurious
                    }
                }
                cmd = cmd_rx.recv() => DialOutcome::Cmd(cmd),
                _ = async {
                    match initial_deadline.filter(|_| initial_phase) {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending().await,
                    }
                } => DialOutcome::TimedOut,
                res = dial_fut => match res {
                    Ok(t) => DialOutcome::Connected(t),
                    Err(e) => DialOutcome::Failed(e),
                },
            }
        };

        let transport = match dial_outcome {
            DialOutcome::Shutdown => break,
            DialOutcome::ShutdownSpurious => continue,
            DialOutcome::Cmd(Some(cmd)) => {
                apply_transport_cmd(
                    cmd,
                    &mut endpoint,
                    &mut parked,
                    &mut remote_login_mode,
                    &mut initial_deadline,
                    &mut attempt,
                );
                continue;
            }
            DialOutcome::Cmd(None) => break,
            DialOutcome::TimedOut => {
                fail_remote_timeout(&shared);
                parked = true;
                initial_deadline = None;
                continue;
            }
            DialOutcome::Connected(t) => t,
            DialOutcome::Failed(e) => {
                tracing::debug!(endpoint = ?endpoint, error = %e, attempt, "client transport connect failed");
                if shared.shutting_down_server.load(Ordering::SeqCst) {
                    shared.push_action(ClientAction::QuitAllDone);
                    shared.wake();
                    break;
                }

                if remote_login_mode && initial_phase {
                    let lang = {
                        let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
                        view.resolved_language()
                    };
                    let (summary, detail, retryable) = classify_remote_connect_error(&e, lang);
                    if !retryable {
                        shared.with_view_mut(|view| {
                            view.set_remote_connect_failed(summary, detail, false);
                        });
                        shared.push_action(ClientAction::Redraw);
                        shared.wake();
                        parked = true;
                        initial_deadline = None;
                        continue;
                    }
                    if initial_deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl) {
                        fail_remote_timeout(&shared);
                        parked = true;
                        initial_deadline = None;
                        continue;
                    }
                } else if remote_login_mode
                    && matches!(e, TransportError::HttpStatus { status: 401 | 403, .. })
                {
                    // Mid-session reconnect rejected because host password was revoked/changed.
                    let eff = shared.with_view_mut(|view| {
                        let mut eff = ViewEffects::default();
                        view.handle_remote_stopped(RemoteStopReason::CredentialsRevoked, &mut eff);
                        eff
                    });
                    if !eff.actions.is_empty() {
                        shared.push_actions(eff.actions);
                    }
                    shared.wake();
                    parked = true;
                    initial_deadline = None;
                    continue;
                }

                let delay = policy.delay_for_attempt(attempt);
                attempt = attempt.saturating_add(1);
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(cmd) => {
                                apply_transport_cmd(
                                    cmd,
                                    &mut endpoint,
                                    &mut parked,
                                    &mut remote_login_mode,
                                    &mut initial_deadline,
                                    &mut attempt,
                                );
                            }
                            None => break,
                        }
                    }
                    _ = async {
                        match initial_deadline.filter(|_| initial_phase) {
                            Some(dl) => tokio::time::sleep_until(dl).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        fail_remote_timeout(&shared);
                        parked = true;
                        initial_deadline = None;
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
                continue;
            }
        };

        let (mut tx, rx) = transport.split();

        // Drain any stale queued outbound frames from the previous dead connection before Hello.
        while outbound_rx.try_recv().is_ok() {}

        // Send Hello immediately on every connection / reconnect.
        let hello = {
            let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
            view.hello_frame()
        };
        if let Err(e) = tx.send(&hello).await {
            tracing::warn!(error = %e, attempt, "failed to send Hello frame");
            let delay = policy.delay_for_attempt(attempt);
            attempt = attempt.saturating_add(1);
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => {
                            apply_transport_cmd(
                                cmd,
                                &mut endpoint,
                                &mut parked,
                                &mut remote_login_mode,
                                &mut initial_deadline,
                                &mut attempt,
                            );
                        }
                        None => break,
                    }
                }
                _ = async {
                    match initial_deadline.filter(|_| initial_phase) {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending().await,
                    }
                } => {
                    fail_remote_timeout(&shared);
                    parked = true;
                    initial_deadline = None;
                }
                _ = tokio::time::sleep(delay) => {}
            }
            continue;
        }

        let mut heartbeat = tokio::time::interval(Duration::from_secs(25));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let _ = heartbeat.tick().await; // consume immediate first tick

        // Pin a single `recv_next_batch` future across `tokio::select!` iterations because
        // `TransportReceiver::recv_batch()` calls `read_ipc_frame` (`read_exact`), which is NOT
        // cancel-safe: other arms waking must never drop an in-progress frame read.
        let mut recv_fut = Box::pin(recv_next_batch(rx));
        let mut rtt_poll_deadline: Option<tokio::time::Instant> = None;
        let mut skip_disconnect_backoff = false;

        loop {
            let (sync_deadline, echo_deadline, needs_rtt_poll, still_initial_sync, allow_compression) = {
                let mut view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
                (
                    view.sync_hold_deadline_at(Instant::now()),
                    view.local_echo_expiry_deadline(),
                    view.needs_remote_rtt_poll(),
                    !view.initial_remote_login_completed(),
                    view.is_remote,
                )
            };
            if needs_rtt_poll {
                if rtt_poll_deadline.is_none() {
                    rtt_poll_deadline =
                        Some(tokio::time::Instant::now() + REMOTE_RTT_POLL_INTERVAL);
                }
            } else {
                rtt_poll_deadline = None;
            }
            let sync_timeout = if remote_login_mode && still_initial_sync {
                initial_deadline
            } else {
                initial_deadline = None;
                None
            };

            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        let _ = tx.close().await;
                        return;
                    }
                }
                cmd = cmd_rx.recv() => {
                    let _ = tx.close().await;
                    match cmd {
                        Some(cmd) => {
                            apply_transport_cmd(
                                cmd,
                                &mut endpoint,
                                &mut parked,
                                &mut remote_login_mode,
                                &mut initial_deadline,
                                &mut attempt,
                            );
                            skip_disconnect_backoff = true;
                            break;
                        }
                        None => return,
                    }
                }
                _ = shared.rtt_poll_notify.notified() => {
                    // Re-evaluate deadlines at the top of the next iteration without dropping `recv_fut`.
                }
                _ = async {
                    match sync_timeout {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending().await,
                    }
                } => {
                    fail_remote_timeout(&shared);
                    parked = true;
                    initial_deadline = None;
                    skip_disconnect_backoff = true;
                    let _ = tx.close().await;
                    break;
                }
                _ = async {
                    match rtt_poll_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let still_needed = {
                        let view = shared.view.lock().unwrap_or_else(|e| e.into_inner());
                        view.needs_remote_rtt_poll()
                    };
                    if still_needed {
                        rtt_poll_deadline =
                            Some(tokio::time::Instant::now() + REMOTE_RTT_POLL_INTERVAL);
                        if let Ok(q) = WireFrame::client_control(&ClientControl::QueryServerStatus)
                            && tx.send(&q).await.is_err()
                        {
                            break;
                        }
                    } else {
                        rtt_poll_deadline = None;
                    }
                }
                _ = async {
                    match sync_deadline {
                        Some(deadline) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                        }
                        None => std::future::pending().await,
                    }
                } => {
                    let expired = shared.with_view_mut(|view| {
                        view.expire_sync_hold_if_due(Instant::now())
                    });
                    if expired {
                        shared.push_action(ClientAction::Redraw);
                        shared.wake();
                    }
                }
                _ = async {
                    match echo_deadline {
                        Some(deadline) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                        }
                        None => std::future::pending().await,
                    }
                } => {
                    let expired = shared.with_view_mut(|view| {
                        view.expire_local_echo_if_due(Instant::now())
                    });
                    if expired {
                        shared.push_action(ClientAction::Redraw);
                        shared.wake();
                    }
                }
                (rx, inbound) = &mut recv_fut => {
                    match inbound {
                        Ok(frames) if !frames.is_empty() => {
                            recv_fut = Box::pin(recv_next_batch(rx));
                            attempt = 0;
                            let (
                                combined_outbound,
                                mut combined_actions,
                                combined_ops,
                                dirtied,
                                proto_mismatch,
                            ) = shared.with_view_mut(|view| {
                                let before = view.dirty_gen();
                                let mut out = Vec::new();
                                let mut acts = Vec::new();
                                let mut ops = Vec::new();
                                let mut mismatch = None;
                                for frame in frames {
                                    match view.handle_server_frame(frame) {
                                        Ok(effects) => {
                                            out.extend(effects.outbound);
                                            acts.extend(effects.actions);
                                            ops.extend(effects.runtime_ops);
                                        }
                                        Err(ClientViewError::ProtocolVersionMismatch {
                                            expected,
                                            actual,
                                        }) => {
                                            mismatch = Some((expected, actual));
                                            break;
                                        }
                                        Err(e) => {
                                            tracing::warn!(
                                                error = %e,
                                                "failed to handle server frame"
                                            );
                                        }
                                    }
                                }
                                shared.is_remote.store(view.is_remote, Ordering::SeqCst);
                                (out, acts, ops, view.dirty_gen() != before, mismatch)
                            });

                            if let Some((expected, actual)) = proto_mismatch {
                                tracing::error!(
                                    expected,
                                    actual,
                                    "server protocol version mismatch; disconnecting"
                                );
                                let exp_s = expected.to_string();
                                let act_s = actual.to_string();
                                shared.with_view_mut(|view| {
                                    let lang = view.resolved_language();
                                    view.status_message = Some(tf(
                                        lang,
                                        StrKey::RuntimeProtocolMismatchShort,
                                        &[("client", exp_s.as_str()), ("server", act_s.as_str())],
                                    ));
                                    view.on_disconnected();
                                    if remote_login_mode {
                                        let summary = tf(
                                            lang,
                                            StrKey::RemoteErrProtocolMismatch,
                                            &[
                                                ("client", exp_s.as_str()),
                                                ("server", act_s.as_str()),
                                            ],
                                        );
                                        view.set_remote_connect_failed(
                                            summary,
                                            String::new(),
                                            false,
                                        );
                                    }
                                });
                                shared.push_action(ClientAction::Redraw);
                                shared.wake();
                                parked = true;
                                initial_deadline = None;
                                skip_disconnect_backoff = true;
                                let _ = tx.close().await;
                                break;
                            }

                            let park_requested = combined_actions
                                .iter()
                                .any(|a| matches!(a, ClientAction::ParkRemoteTransport));
                            for out in combined_outbound {
                                let _ = outbound_tx.send(out);
                            }
                            let ops_dirtied = run_runtime_ops(
                                &shared,
                                &config_path,
                                &state_dir,
                                &outbound_tx,
                                &cmd_tx,
                                combined_ops,
                                &mut combined_actions,
                            );
                            let had_actions = !combined_actions.is_empty();
                            if had_actions {
                                shared.push_actions(combined_actions);
                            }
                            if dirtied || ops_dirtied || had_actions {
                                shared.wake();
                            }
                            if park_requested {
                                parked = true;
                                initial_deadline = None;
                                skip_disconnect_backoff = true;
                                let _ = tx.close().await;
                                break;
                            }
                        }
                        Ok(_) => {
                            // Clean EOF / WS Close(None)
                            break;
                        }
                        Err(TransportError::RemoteClosed { code: Some(1008), reason })
                            if remote_login_mode =>
                        {
                            if still_initial_sync {
                                shared.with_view_mut(|view| {
                                    let lang = view.resolved_language();
                                    view.set_remote_connect_failed(
                                        t(lang, StrKey::RemoteErrAuth401).to_string(),
                                        reason,
                                        false,
                                    );
                                });
                                shared.push_action(ClientAction::Redraw);
                                shared.wake();
                            } else {
                                let eff = shared.with_view_mut(|view| {
                                    let mut eff = ViewEffects::default();
                                    view.handle_remote_stopped(
                                        RemoteStopReason::CredentialsRevoked,
                                        &mut eff,
                                    );
                                    eff
                                });
                                if !eff.actions.is_empty() {
                                    shared.push_actions(eff.actions);
                                }
                                shared.wake();
                            }
                            parked = true;
                            initial_deadline = None;
                            skip_disconnect_backoff = true;
                            let _ = tx.close().await;
                            break;
                        }
                        Err(e) => {
                            tracing::debug!(error = %e, "transport recv error");
                            break;
                        }
                    }
                }
                outbound = outbound_rx.recv() => {
                    match outbound {
                        Some(first) => {
                            let batch = coalesce_outbound_frames(first, &mut outbound_rx);
                            let mut send_err = None;
                            for (is_attachment, slice) in partition_outbound_for_send(&batch) {
                                let res = if is_attachment {
                                    // Track 3 / P0-1: AttachmentUpload is NEVER batched and NEVER compressed.
                                    tx.send(&slice[0]).await
                                } else {
                                    tx.send_batch(slice, allow_compression).await
                                };
                                if let Err(e) = res {
                                    send_err = Some(e);
                                    break;
                                }
                            }
                            if let Some(e) = send_err {
                                tracing::debug!(error = %e, "transport send error");
                                break;
                            }
                        }
                        None => {
                            let _ = tx.close().await;
                            return;
                        }
                    }
                }
                _ = heartbeat.tick() => {
                    ping_nonce = ping_nonce.wrapping_add(1);
                    if let Ok(ping) = WireFrame::client_control(&ClientControl::Ping { nonce: ping_nonce })
                        && tx.send(&ping).await.is_err()
                    {
                        break;
                    }
                }
            }
        }

        if !parked && !skip_disconnect_backoff {
            shared.with_view_mut(|view| view.on_disconnected());
        }

        if shared.shutting_down_server.load(Ordering::SeqCst) {
            shared.push_action(ClientAction::QuitAllDone);
            shared.wake();
            break;
        }

        if parked || skip_disconnect_backoff {
            continue;
        }

        shared.push_action(ClientAction::Redraw);
        shared.wake();

        let delay = policy.delay_for_attempt(attempt);
        attempt = attempt.saturating_add(1);
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(cmd) => {
                        apply_transport_cmd(
                            cmd,
                            &mut endpoint,
                            &mut parked,
                            &mut remote_login_mode,
                            &mut initial_deadline,
                            &mut attempt,
                        );
                    }
                    None => break,
                }
            }
            _ = async {
                match initial_deadline.filter(|_| initial_phase) {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending().await,
                }
            } => {
                fail_remote_timeout(&shared);
                parked = true;
                initial_deadline = None;
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }
}
