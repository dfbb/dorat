use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ResizeReason, ServerControl, SnapshotPhase,
    WireFrame, read_ipc_frame, write_ipc_frame,
};
use dorat_core::workspace::TabExitState;
#[cfg(unix)]
use dorat_server::ServerError;
use dorat_server::{
    CONTINUATION_MAX_BYTES, ClientOutbound, HISTORY_INTERLEAVE_INTERVAL, MAX_OUTBOUND_BYTES,
    MAX_OUTBOUND_FRAMES, ServerManager, ServerOpts, create_client_outbound,
    create_client_outbound_with_limits, is_local_server_running, run_server_with_manager,
    send_server_admin_cmd,
};
use dorat_vt::{SnapshotRestore, vt_build_id};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let mut rnd = [0u8; 6];
        let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut rnd)
        });
        let name = format!(
            "dorat-srv-{label}-{}-{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            rnd[0],
            rnd[1],
            rnd[2],
            rnd[3]
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn opts(&self) -> ServerOpts {
        ServerOpts {
            config_path: self.path.join("config.toml"),
            state_dir: self.path.join("state"),
            install_signal_handlers: false,
            watch_config: false,
            enable_remote_http: false,
        }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn drain_available_frames(out: &mut ClientOutbound) -> Vec<WireFrame> {
    let mut frames = Vec::new();
    while let Some(f) = out.try_next_frame() {
        frames.push(f);
    }
    frames
}

fn extract_controls(frames: &[WireFrame]) -> Vec<ServerControl> {
    frames
        .iter()
        .filter_map(|f| f.parse_server_control().ok().flatten())
        .collect()
}

async fn recv_control_until<F>(
    out: &mut ClientOutbound,
    timeout: Duration,
    mut pred: F,
) -> Option<ServerControl>
where
    F: FnMut(&ServerControl) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        match tokio::time::timeout(deadline - now, out.next_frame()).await {
            Ok(Some(frame)) => {
                if let Ok(Some(ctrl)) = frame.parse_server_control()
                    && pred(&ctrl)
                {
                    return Some(ctrl);
                }
            }
            Ok(None) | Err(_) => return None,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_mobile_reconnect_does_not_hijack_focused_desktop() {
    let tmp = TempDirGuard::new("mobile-resize");
    let mut opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts.clone()).expect("create server manager");
    opts.watch_config = false;

    // 1. Connect local desktop client -> auto-creates unnamed workspace + 1 tab.
    let (desktop_id, mut desktop_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        desktop_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();

    let desktop_init = drain_available_frames(&mut desktop_out);
    let desktop_ctrls = extract_controls(&desktop_init);
    assert!(
        desktop_ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::Welcome { is_local: true, .. })),
        "desktop must receive Welcome"
    );

    let (_, tabs, _) = mgr.workspaces_snapshot();
    assert_eq!(tabs.len(), 1, "initial local connect should create 1 tab");
    let tab_id = tabs[0].id.clone();

    // Desktop attaches, focuses tab, and resizes to 140x40.
    mgr.process_client_control(
        desktop_id,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: Some(140),
            rows: Some(40),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            reason: Some(ResizeReason::DesktopFocus),
        },
    )
    .await
    .unwrap();
    mgr.process_client_control(
        desktop_id,
        ClientControl::SetFocus {
            tab_id: Some(tab_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut desktop_out);

    let tab = mgr.tab_session(&tab_id).unwrap();
    assert_eq!(tab.size().cols, 140);
    assert_eq!(tab.size().rows, 40);

    // 2. Connect mobile/Web client and attach with WebInitialAttach at 80x71.
    let (web_id, mut web_out) = mgr.register_client(false, Some("tok-web-1".to_string()));
    mgr.process_client_control(
        web_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::Web,
            vt_build_id: Some("web-xterm".to_string()),
            supports_snapshot: false,
            dark: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut web_out);

    mgr.process_client_control(
        web_id,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: None,
            prefer_snapshot: false,
            cols: Some(80),
            rows: Some(71),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            reason: Some(ResizeReason::WebInitialAttach),
        },
    )
    .await
    .unwrap();

    // Also send explicit WebInitialAttach ResizeTab while desktop is focused.
    mgr.process_client_control(
        web_id,
        ClientControl::ResizeTab {
            tab_id: tab_id.clone(),
            cols: 80,
            rows: 71,
            cell_w_px: 8,
            cell_h_px: 16,
            reason: ResizeReason::WebInitialAttach,
        },
    )
    .await
    .unwrap();

    let web_frames = drain_available_frames(&mut web_out);
    assert!(
        web_frames
            .iter()
            .any(|f| matches!(f, WireFrame::FormatterSync { cols: 140, rows: 40, .. })),
        "Web attach must receive FormatterSync preserving focused desktop 140x40 grid"
    );
    assert_eq!(
        (tab.size().cols, tab.size().rows),
        (140, 40),
        "mobile WebInitialAttach must NOT hijack focused desktop size"
    );

    // 3. Explicit ManualFit from Web DOES take effect.
    mgr.process_client_control(
        web_id,
        ClientControl::ResizeTab {
            tab_id: tab_id.clone(),
            cols: 80,
            rows: 71,
            cell_w_px: 8,
            cell_h_px: 16,
            reason: ResizeReason::ManualFit,
        },
    )
    .await
    .unwrap();
    assert_eq!((tab.size().cols, tab.size().rows), (80, 71));

    // Sub-minimum 40x10 is strictly clamped to 80x25.
    mgr.process_client_control(
        web_id,
        ClientControl::ResizeTab {
            tab_id: tab_id.clone(),
            cols: 40,
            rows: 10,
            cell_w_px: 8,
            cell_h_px: 16,
            reason: ResizeReason::ManualFit,
        },
    )
    .await
    .unwrap();
    assert_eq!((tab.size().cols, tab.size().rows), (80, 25));

    // 4. Desktop regains focus -> immediately restores 140x40.
    mgr.process_client_control(
        desktop_id,
        ClientControl::ResizeTab {
            tab_id: tab_id.clone(),
            cols: 140,
            rows: 40,
            cell_w_px: 8,
            cell_h_px: 16,
            reason: ResizeReason::DesktopFocus,
        },
    )
    .await
    .unwrap();
    assert_eq!((tab.size().cols, tab.size().rows), (140, 40));

    // 5. Once desktop blurs, WebInitialAttach IS accepted.
    mgr.process_client_control(
        desktop_id,
        ClientControl::SetFocus {
            tab_id: Some(tab_id.clone()),
            focused: false,
        },
    )
    .await
    .unwrap();
    mgr.process_client_control(
        web_id,
        ClientControl::ResizeTab {
            tab_id: tab_id.clone(),
            cols: 96,
            rows: 32,
            cell_w_px: 8,
            cell_h_px: 16,
            reason: ResizeReason::WebInitialAttach,
        },
    )
    .await
    .unwrap();
    assert_eq!((tab.size().cols, tab.size().rows), (96, 32));

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_live_seq_preempts_lazy_snapshot_history_and_evicts_slow_client() {
    let tmp = TempDirGuard::new("lazy-snapshot");
    let opts = tmp.opts();
    // Allow 16 MiB scrollback so snapshot history cleanly exceeds the 4 MiB live queue cap.
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\nscrollback_max_bytes = 16777216\n",
    )
    .unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    let (init_id, mut init_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        init_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut init_out);
    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();
    mgr.disconnect_client(init_id);

    // Fill scrollback with varied, high-entropy colored lines so encoded snapshot > 4 MiB
    // with many 32 KiB record-aligned history chunks (testing 8 MiB-class lazy history).
    let mut rng: u64 = 0x517c_c1b7_2722_0a95;
    let mut batch = Vec::with_capacity(64 * 1024);
    for line_idx in 0..42_000u32 {
        let fg = (line_idx % 216) + 16;
        batch.extend_from_slice(format!("\x1b[38;5;{fg}mL{line_idx:05}:").as_bytes());
        for _ in 0..9 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let chunk = format!("{:016x}", rng);
            batch.extend_from_slice(&chunk.as_bytes()[..8]);
        }
        batch.extend_from_slice(b"\r\n");
        if batch.len() >= 60 * 1024 {
            mgr.inject_tab_output(&tab_id, std::mem::take(&mut batch));
        }
    }
    if !batch.is_empty() {
        mgr.inject_tab_output(&tab_id, batch);
    }

    // 1. Connect fast client and attach with prefer_snapshot = true.
    let (fast_id, mut fast_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        fast_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut fast_out);

    mgr.process_client_control(
        fast_id,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            reason: None,
        },
    )
    .await
    .unwrap();

    // History sits in lazy HistoryCursor (> 4 MiB snapshot budget), NEVER tripping 4 MiB live cap!
    assert!(!fast_out.is_evicted(), "large snapshot history must NOT evict client");
    assert!(
        fast_out.high_prio_bytes() < MAX_OUTBOUND_BYTES,
        "history chunks must NOT be counted in high_prio live queue bytes (got {})",
        fast_out.high_prio_bytes()
    );
    let snap_budget_in_flight = mgr.snapshot_budget().used_bytes();
    assert!(
        snap_budget_in_flight > MAX_OUTBOUND_BYTES,
        "expected > 4 MiB in-flight lazy snapshot to verify 4 MiB live queue separation, got {snap_budget_in_flight} bytes"
    );
    assert!(
        fast_out.pending_history_chunks() >= 10,
        "expected multiple lazy history chunks, got {}",
        fast_out.pending_history_chunks()
    );

    // Pull Ready frame first (must precede any live seq > snapshot_seq).
    let ready_frame = fast_out.try_next_frame().expect("expected SnapshotPhase::Ready");
    let (snapshot_seq, ready_data) = match ready_frame {
        WireFrame::SnapshotChunk {
            phase: SnapshotPhase::Ready,
            snapshot_seq,
            data,
            ..
        } => (snapshot_seq, data),
        other => panic!("expected SnapshotPhase::Ready first, got {other:?}"),
    };
    let mut restore =
        SnapshotRestore::from_ready_chunk(&ready_data, true, CONTINUATION_MAX_BYTES)
            .expect("client must decode Ready chunk cleanly");

    // Pull ONE lazy HistoryRecord chunk.
    let first_hist = fast_out
        .try_next_frame()
        .expect("expected first HistoryRecord");
    match first_hist {
        WireFrame::SnapshotChunk {
            phase: SnapshotPhase::HistoryRecord,
            data,
            ..
        } => {
            restore
                .decode_history_record(&data)
                .expect("decode first history chunk");
        }
        other => panic!("expected HistoryRecord, got {other:?}"),
    }
    assert!(
        fast_out.pending_history_chunks() > 0,
        "still more lazy history chunks pending"
    );

    // Inject TWO live outputs while history is still streaming -> live seq MUST preempt history!
    mgr.inject_tab_output(&tab_id, b"LIVE_PREEMPT_1\r\n".to_vec());
    mgr.inject_tab_output(&tab_id, b"LIVE_PREEMPT_2\r\n".to_vec());

    let p1 = fast_out
        .try_next_frame()
        .expect("live frame 1 must preempt history");
    match p1 {
        WireFrame::PtyOutput { seq, data, .. } => {
            assert_eq!(seq, snapshot_seq + 1);
            assert_eq!(&data[..], b"LIVE_PREEMPT_1\r\n");
            restore.terminal_mut().vt_write(&data);
        }
        other => panic!("expected preempting PtyOutput seq+1, got {other:?}"),
    }

    let p2 = fast_out
        .try_next_frame()
        .expect("live frame 2 must preempt history");
    match p2 {
        WireFrame::PtyOutput { seq, data, .. } => {
            assert_eq!(seq, snapshot_seq + 2);
            assert_eq!(&data[..], b"LIVE_PREEMPT_2\r\n");
            restore.terminal_mut().vt_write(&data);
        }
        other => panic!("expected preempting PtyOutput seq+2, got {other:?}"),
    }

    // Drain remaining lazy HistoryRecord chunks until Finish.
    let mut history_chunks_seen = 1usize;
    let mut saw_finish = false;
    while let Some(frame) = fast_out.try_next_frame() {
        match frame {
            WireFrame::SnapshotChunk {
                phase: SnapshotPhase::HistoryRecord,
                data,
                ..
            } => {
                history_chunks_seen += 1;
                restore
                    .decode_history_record(&data)
                    .expect("decode lazy history chunk");
            }
            WireFrame::SnapshotChunk {
                phase: SnapshotPhase::Finish,
                ..
            } => {
                restore.finish_history();
                saw_finish = true;
                break;
            }
            WireFrame::PtyOutput { data, .. } => {
                restore.terminal_mut().vt_write(&data);
            }
            _ => {}
        }
    }
    assert!(saw_finish, "must terminate lazy history with SnapshotPhase::Finish");
    assert!(history_chunks_seen >= 10);
    assert!(
        !fast_out.is_evicted(),
        "fast client must finish full history without eviction"
    );
    assert_eq!(
        mgr.snapshot_budget().used_bytes(),
        0,
        "global snapshot budget lease must be released upon Finish"
    );

    // 2. Slow client backpressure:
    //    (a) Flooding live `PtyOutput` on a single tab sheds ONLY that tab (releasing its
    //        snapshot budget and sending `ResyncRequired { tab_id }`) without killing the connection.
    //    (b) Flooding control frames past `MAX_OUTBOUND_FRAMES` evicts the entire connection.
    let (slow_id, mut slow_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        slow_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut slow_out);
    mgr.process_client_control(
        slow_id,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            reason: None,
        },
    )
    .await
    .unwrap();
    assert!(mgr.snapshot_budget().used_bytes() > 0);

    // Flood more than MAX_OUTBOUND_FRAMES live frames without draining slow_out,
    // while draining fast_out so fast client stays healthy.
    for i in 0..(MAX_OUTBOUND_FRAMES + 40) {
        mgr.inject_tab_output(&tab_id, format!("burst-{i}\n").into_bytes());
        while fast_out.try_next_frame().is_some() {}
    }

    assert!(
        !slow_out.is_evicted(),
        "noisy tab PtyOutput overflow should shed that tab rather than killing the entire connection"
    );
    assert!(!fast_out.is_evicted(), "healthy fast client must remain connected");
    assert_eq!(
        mgr.snapshot_budget().used_bytes(),
        0,
        "shedding lagged tab must release its snapshot budget lease immediately"
    );

    let shed_frame = slow_out
        .try_next_frame()
        .expect("shed tab should emit ResyncRequired { tab_id }");
    assert!(
        matches!(
            shed_frame.parse_server_control().unwrap(),
            Some(ServerControl::ResyncRequired { tab_id: ref tid, .. }) if tid == &tab_id
        ),
        "expected ResyncRequired for tab_id={tab_id}, got {shed_frame:?}"
    );
    // Lagged tab was unsubscribed: further output on `tab_id` does not enqueue to `slow_out`.
    mgr.inject_tab_output(&tab_id, b"after-shed\n".to_vec());
    while fast_out.try_next_frame().is_some() {}
    assert!(
        slow_out.try_next_frame().is_none(),
        "unsubscribed lagged tab must not continue enqueueing frames"
    );

    // Flooding control frames beyond MAX_OUTBOUND_FRAMES DOES evict the entire connection.
    for i in 0..(MAX_OUTBOUND_FRAMES + 16) {
        mgr.process_client_control(slow_id, ClientControl::Ping { nonce: i as u64 })
            .await
            .unwrap();
    }
    assert!(
        slow_out.is_evicted(),
        "stalled slow client exceeding MAX_OUTBOUND_FRAMES with control frames must be evicted"
    );
    let final_frame = slow_out
        .next_frame()
        .await
        .expect("evicted client should receive ResyncRequired before close");
    assert!(
        matches!(
            final_frame.parse_server_control().unwrap(),
            Some(ServerControl::ResyncRequired { .. })
        ),
        "expected ResyncRequired, got {final_frame:?}"
    );
    assert!(
        slow_out.next_frame().await.is_none(),
        "evicted client outbound stream must close after ResyncRequired"
    );

    // 3. Protocol version mismatch rejects cleanly; vt_build_id skew falls back to FormatterSync.
    let (bad_ver_id, mut bad_ver_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        bad_ver_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION + 99,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: None,
        },
    )
    .await
    .unwrap();
    let err_frame = bad_ver_out
        .next_frame()
        .await
        .expect("mismatch must emit Error");
    assert!(matches!(
        err_frame.parse_server_control().unwrap(),
        Some(ServerControl::Error { ref code, .. }) if code == "protocol_version_mismatch"
    ));
    assert!(bad_ver_out.next_frame().await.is_none());

    let (skew_id, mut skew_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        skew_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some("vt-older-skew-id".to_string()),
            supports_snapshot: true,
            dark: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut skew_out);
    mgr.process_client_control(
        skew_id,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            reason: None,
        },
    )
    .await
    .unwrap();
    let skew_frames = drain_available_frames(&mut skew_out);
    assert!(
        skew_frames
            .iter()
            .any(|f| matches!(f, WireFrame::FormatterSync { .. })),
        "vt_build_id mismatch must fall back to FormatterSync"
    );

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_focus_or_aggregation_gated_by_mode_1004() {
    let tmp = TempDirGuard::new("focus-1004");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    // Connect client A (LocalDesktop) and client B (RemoteDesktop), and create 2 tabs.
    let (client_a, mut out_a) = mgr.register_client(true, None);
    mgr.process_client_control(
        client_a,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let (workspaces, tabs, _) = mgr.workspaces_snapshot();
    let ws_id = workspaces[0].id.clone();
    let tab1_id = tabs[0].id.clone();

    mgr.process_client_control(
        client_a,
        ClientControl::CreateTab {
            workspace_id: ws_id,
            cwd: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
        },
    )
    .await
    .unwrap();
    let (_, tabs2, _) = mgr.workspaces_snapshot();
    let tab2_id = tabs2
        .iter()
        .find(|t| t.id != tab1_id)
        .unwrap()
        .id
        .clone();

    let (client_b, mut out_b) = mgr.register_client(false, Some("tok-b".to_string()));
    mgr.process_client_control(
        client_b,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::RemoteDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: None,
        },
    )
    .await
    .unwrap();

    let _ = drain_available_frames(&mut out_a);
    let _ = drain_available_frames(&mut out_b);

    let tab1 = mgr.tab_session(&tab1_id).unwrap();
    let mut tap_rx = tab1.install_pty_write_tap();

    // Phase 1: mode 1004 is OFF -> focusing & blurring MUST NOT inject \x1b[I or \x1b[O.
    assert!(!tab1.is_mode_enabled(1004, false));
    mgr.process_client_control(
        client_a,
        ClientControl::SetFocus {
            tab_id: Some(tab1_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();
    mgr.process_client_control(
        client_a,
        ClientControl::SetFocus {
            tab_id: Some(tab1_id.clone()),
            focused: false,
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let mut written_off = Vec::new();
    while let Ok(chunk) = tap_rx.try_recv() {
        written_off.extend_from_slice(&chunk);
    }
    assert!(
        !written_off.windows(3).any(|w| w == b"\x1b[I" || w == b"\x1b[O"),
        "must NOT inject focus sequences when mode 1004 is disabled; saw {:?}",
        String::from_utf8_lossy(&written_off)
    );

    // Phase 2: enable DEC private mode ?1004 -> verify logical-OR aggregation.
    mgr.inject_tab_output(&tab1_id, b"\x1b[?1004h".to_vec());
    assert!(tab1.is_mode_enabled(1004, false));

    // 0 -> 1 (client A focuses): emits single \x1b[I.
    mgr.process_client_control(
        client_a,
        ClientControl::SetFocus {
            tab_id: Some(tab1_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();
    let ev1 = tokio::time::timeout(Duration::from_secs(1), tap_rx.recv())
        .await
        .expect("timed out waiting for focus-in")
        .expect("tap closed");
    assert_eq!(ev1, b"\x1b[I");

    // 1 -> 2 (client B also focuses tab1): MUST NOT emit duplicate \x1b[I.
    mgr.process_client_control(
        client_b,
        ClientControl::SetFocus {
            tab_id: Some(tab1_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();
    // 2 -> 1 (client A blurs): MUST NOT emit \x1b[O while client B is still focused.
    mgr.process_client_control(
        client_a,
        ClientControl::SetFocus {
            tab_id: Some(tab1_id.clone()),
            focused: false,
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        tap_rx.try_recv().is_err(),
        "no focus escape should be injected on 1->2 or 2->1 transitions"
    );

    // 1 -> 0 (client B blurs): emits single \x1b[O.
    mgr.process_client_control(
        client_b,
        ClientControl::SetFocus {
            tab_id: Some(tab1_id.clone()),
            focused: false,
        },
    )
    .await
    .unwrap();
    let ev2 = tokio::time::timeout(Duration::from_secs(1), tap_rx.recv())
        .await
        .expect("timed out waiting for focus-out")
        .expect("tap closed");
    assert_eq!(ev2, b"\x1b[O");

    // Phase 3: Side-effect routing (OSC 52 write, OSC 9 notification, Bell).
    // Client A focuses tab1; then Client B focuses tab2 (making Client B the single most-recently-focused client!).
    mgr.process_client_control(
        client_a,
        ClientControl::SetFocus {
            tab_id: Some(tab1_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();
    mgr.process_client_control(
        client_b,
        ClientControl::SetFocus {
            tab_id: Some(tab2_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out_a);
    let _ = drain_available_frames(&mut out_b);

    // OSC 52 clipboard write on tab1 ("hello" == base64 "aGVsbG8="): ONLY Client A receives it!
    mgr.inject_tab_output(&tab1_id, b"\x1b]52;c;aGVsbG8=\x07".to_vec());
    let ctrls_a = extract_controls(&drain_available_frames(&mut out_a));
    let ctrls_b = extract_controls(&drain_available_frames(&mut out_b));
    assert!(
        ctrls_a.iter().any(|c| matches!(
            c,
            ServerControl::ClipboardWrite { tab_id, text } if tab_id == &tab1_id && text == "hello"
        )),
        "focused viewer of tab1 (Client A) must receive OSC 52 ClipboardWrite; got {ctrls_a:?}"
    );
    assert!(
        !ctrls_b
            .iter()
            .any(|c| matches!(c, ServerControl::ClipboardWrite { .. })),
        "client viewing tab2 (Client B) must NOT receive tab1's OSC 52 ClipboardWrite"
    );

    // OSC 9 DesktopNotification on tab1:
    // - TabAttention broadcasts to BOTH A and B
    // - DesktopNotification unicasts ONLY to single most-recently-focused client (Client B, even though viewing tab2!)
    mgr.inject_tab_output(&tab1_id, b"\x1b]9;Agent completed build\x07".to_vec());
    let ctrls_a = extract_controls(&drain_available_frames(&mut out_a));
    let ctrls_b = extract_controls(&drain_available_frames(&mut out_b));
    assert!(ctrls_a.iter().any(|c| matches!(
        c,
        ServerControl::TabAttention { tab_id, attention: true } if tab_id == &tab1_id
    )));
    assert!(ctrls_b.iter().any(|c| matches!(
        c,
        ServerControl::TabAttention { tab_id, attention: true } if tab_id == &tab1_id
    )));
    assert!(
        !ctrls_a
            .iter()
            .any(|c| matches!(c, ServerControl::DesktopNotification { .. })),
        "DesktopNotification must NOT duplicate to Client A"
    );
    assert!(
        ctrls_b.iter().any(|c| matches!(
            c,
            ServerControl::DesktopNotification { tab_id, body, .. }
                if tab_id == &tab1_id && body.contains("Agent completed build")
        )),
        "single most-recently-focused client (Client B) must receive tab1's DesktopNotification; got {ctrls_b:?}"
    );

    // Bell on tab1: broadcasts TabAttention to all + unicasts DesktopNotification to single target (Client B).
    mgr.inject_tab_output(&tab1_id, b"\x07".to_vec());
    let ctrls_a = extract_controls(&drain_available_frames(&mut out_a));
    let ctrls_b = extract_controls(&drain_available_frames(&mut out_b));
    assert!(ctrls_a.iter().any(|c| matches!(
        c,
        ServerControl::TabAttention { tab_id, attention: true } if tab_id == &tab1_id
    )));
    assert!(ctrls_b.iter().any(|c| matches!(
        c,
        ServerControl::TabAttention { tab_id, attention: true } if tab_id == &tab1_id
    )));
    assert!(
        !ctrls_a
            .iter()
            .any(|c| matches!(c, ServerControl::DesktopNotification { .. }))
    );
    assert!(ctrls_b.iter().any(|c| matches!(
        c,
        ServerControl::DesktopNotification { tab_id, .. } if tab_id == &tab1_id
    )));

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_remote_client_cannot_shutdown_or_spoof_desktop_focus() {
    let tmp = TempDirGuard::new("authz");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    // 1. Local desktop creates initial tab and resizes to 132x36.
    let (local_gui, mut local_gui_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        local_gui,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();

    mgr.process_client_control(
        local_gui,
        ClientControl::ResizeTab {
            tab_id: tab_id.clone(),
            cols: 132,
            rows: 36,
            cell_w_px: 8,
            cell_h_px: 16,
            reason: ResizeReason::DesktopFocus,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut local_gui_out);
    let tab = mgr.tab_session(&tab_id).unwrap();
    assert_eq!((tab.size().cols, tab.size().rows), (132, 36));

    // 2. Remote Web client attempts ShutdownServer, RequestNewLocalWindow, and spoofing DesktopFocus.
    let (web_id, mut web_out) = mgr.register_client(false, Some("tok-web".to_string()));
    mgr.process_client_control(
        web_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::Web,
            vt_build_id: Some("web-xterm".to_string()),
            supports_snapshot: false,
            dark: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut web_out);

    mgr.process_client_control(web_id, ClientControl::ShutdownServer)
        .await
        .unwrap();
    mgr.process_client_control(web_id, ClientControl::RequestNewLocalWindow)
        .await
        .unwrap();
    for spoof_reason in [
        ResizeReason::DesktopFocus,
        ResizeReason::DesktopTabSwitch,
        ResizeReason::DesktopResize,
    ] {
        mgr.process_client_control(
            web_id,
            ClientControl::ResizeTab {
                tab_id: tab_id.clone(),
                cols: 80,
                rows: 25,
                cell_w_px: 8,
                cell_h_px: 16,
                reason: spoof_reason,
            },
        )
        .await
        .unwrap();
    }

    let web_ctrls = extract_controls(&drain_available_frames(&mut web_out));
    let forbidden_count = web_ctrls
        .iter()
        .filter(|c| matches!(c, ServerControl::Error { code, .. } if code == "forbidden"))
        .count();
    let spoof_reject_count = web_ctrls
        .iter()
        .filter(|c| {
            matches!(c, ServerControl::Error { code, .. } if code == "forbidden_resize_reason")
        })
        .count();
    assert_eq!(forbidden_count, 2, "remote ShutdownServer + RequestNewLocalWindow must be forbidden");
    assert_eq!(spoof_reject_count, 3, "all 3 spoofed desktop resize reasons from Web must be rejected");
    assert!(!mgr.is_shutting_down(), "remote client must NOT shut down server");
    assert_eq!(
        (tab.size().cols, tab.size().rows),
        (132, 36),
        "spoofed desktop resize from Web must NOT alter tab size"
    );

    // 3. Remote transport attempting to spoof Hello { client_kind: LocalDesktop } still cannot escalate!
    let (spoof_id, mut spoof_out) = mgr.register_client(false, Some("tok-spoof".to_string()));
    mgr.process_client_control(
        spoof_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: None,
        },
    )
    .await
    .unwrap();
    let spoof_hello = extract_controls(&drain_available_frames(&mut spoof_out));
    assert!(spoof_hello
        .iter()
        .any(|c| matches!(c, ServerControl::Welcome { is_local: false, .. })));

    mgr.process_client_control(spoof_id, ClientControl::ShutdownServer)
        .await
        .unwrap();
    mgr.process_client_control(spoof_id, ClientControl::RequestNewLocalWindow)
        .await
        .unwrap();
    let spoof_ctrls = extract_controls(&drain_available_frames(&mut spoof_out));
    assert_eq!(
        spoof_ctrls
            .iter()
            .filter(|c| matches!(c, ServerControl::Error { code, .. } if code == "forbidden"))
            .count(),
        2
    );
    assert!(!mgr.is_shutting_down());

    // 4. Genuine local IPC admin client CAN relay RequestNewLocalWindow and invoke ShutdownServer.
    let (local_admin, mut admin_out) = mgr.register_client(true, None);
    mgr.process_client_control(local_admin, ClientControl::RequestNewLocalWindow)
        .await
        .unwrap();
    let admin_ctrls = extract_controls(&drain_available_frames(&mut admin_out));
    let gui_ctrls = extract_controls(&drain_available_frames(&mut local_gui_out));
    assert!(admin_ctrls
        .iter()
        .any(|c| matches!(c, ServerControl::OpenNewWindow)));
    assert!(gui_ctrls
        .iter()
        .any(|c| matches!(c, ServerControl::OpenNewWindow)));

    mgr.process_client_control(local_admin, ClientControl::QueryServerStatus)
        .await
        .unwrap();
    let status_ctrls = extract_controls(&drain_available_frames(&mut admin_out));
    assert!(status_ctrls.iter().any(|c| matches!(
        c,
        ServerControl::ServerStatusReport {
            local_clients: 1,
            remote_clients: 2,
            ..
        }
    )));

    mgr.process_client_control(local_admin, ClientControl::ShutdownServer)
        .await
        .unwrap();
    assert!(mgr.is_shutting_down(), "local IPC client MUST be allowed to shut down server");
    let shutdown_reply = admin_out
        .next_frame()
        .await
        .expect("ShutdownServer must send ack frame");
    assert!(matches!(
        shutdown_reply.parse_server_control().unwrap(),
        Some(ServerControl::Pong { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_named_workspace_restart_recovery_and_tab_restart_keeps_buffer() {
    let tmp = TempDirGuard::new("restart-recovery");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let saved_cwd_raw = tmp.path.join("project_dir");
    std::fs::create_dir_all(&saved_cwd_raw).unwrap();
    let saved_cwd = std::fs::canonicalize(&saved_cwd_raw).unwrap();
    let saved_cwd_str = saved_cwd.to_string_lossy().into_owned();

    // --- Server instance #1: create named + empty-named + unnamed workspaces ---
    let work_tab_id: String;
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("start server #1");
        let (cid, mut out) = mgr1.register_client(true, None);
        mgr1.process_client_control(
            cid,
            ClientControl::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: ClientKind::LocalDesktop,
                vt_build_id: Some(vt_build_id().to_string()),
                supports_snapshot: true,
                dark: Some(true),
            },
        )
        .await
        .unwrap();
        // Auto-created unnamed workspace exists now (should NOT persist across restart).

        // Create named workspace "Work" with 1 tab.
        mgr1.process_client_control(
            cid,
            ClientControl::CreateWorkspace {
                name: Some("Work".to_string()),
                color: "#a6e3a1".to_string(),
                icon: "code".to_string(),
                cwd: None,
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
            },
        )
        .await
        .unwrap();

        let (wss, _, _) = mgr1.workspaces_snapshot();
        let work_ws = wss
            .iter()
            .find(|w| w.name.as_deref() == Some("Work"))
            .expect("Work workspace created");
        work_tab_id = work_ws.tab_ids[0].clone();

        // Update saved cwd via OSC 7 (just like a real shell prompt hook).
        let osc7 = format!("\x1b]7;file://localhost{saved_cwd_str}\x07");
        mgr1.inject_tab_output(&work_tab_id, osc7.into_bytes());

        // Create named workspace "EmptyNamed" and close its only tab -> persists EMPTY (0 tabs).
        mgr1.process_client_control(
            cid,
            ClientControl::CreateWorkspace {
                name: Some("EmptyNamed".to_string()),
                color: "#f9e2af".to_string(),
                icon: "folder".to_string(),
                cwd: None,
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
            },
        )
        .await
        .unwrap();
        let (wss2, _, _) = mgr1.workspaces_snapshot();
        let empty_ws = wss2
            .iter()
            .find(|w| w.name.as_deref() == Some("EmptyNamed"))
            .unwrap();
        let empty_tab_id = empty_ws.tab_ids[0].clone();
        mgr1.process_client_control(
            cid,
            ClientControl::CloseTab {
                tab_id: empty_tab_id,
            },
        )
        .await
        .unwrap();

        let _ = drain_available_frames(&mut out);
        mgr1.shutdown();
    }

    // --- Server instance #2: restart recovery from state_dir/workspaces.json ---
    let mgr2 = ServerManager::new(opts).expect("start server #2");
    let (wss, tabs, _) = mgr2.workspaces_snapshot();
    assert_eq!(
        wss.len(),
        2,
        "only the 2 named workspaces should restore (unnamed workspace excluded)"
    );
    let restored_work = wss
        .iter()
        .find(|w| w.name.as_deref() == Some("Work"))
        .expect("Work workspace restored");
    let restored_empty = wss
        .iter()
        .find(|w| w.name.as_deref() == Some("EmptyNamed"))
        .expect("EmptyNamed workspace restored");
    assert_eq!(restored_work.tab_ids, vec![work_tab_id.clone()]);
    assert!(
        restored_empty.tab_ids.is_empty(),
        "empty named workspace MUST stay at 0 tabs (never spawn zombie shell)"
    );
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].cwd.as_deref(), Some(saved_cwd_str.as_str()));

    let (cid2, mut out2) = mgr2.register_client(true, None);
    mgr2.process_client_control(
        cid2,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out2);

    // Verify restored PTY started at the saved cwd!
    mgr2.process_client_frame(
        cid2,
        WireFrame::PtyInput {
            tab_id: work_tab_id.clone(),
            data: Bytes::from_static(b"pwd\n"),
        },
    )
    .await
    .unwrap();
    let work_sess = mgr2.tab_session(&work_tab_id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_saved_cwd = false;
    while Instant::now() < deadline {
        // Strip soft-wrap newlines because macOS temp paths exceed 80 columns.
        let unwrapped: String = work_sess
            .viewport_plain_text()
            .unwrap_or_default()
            .chars()
            .filter(|&c| c != '\n' && c != '\r')
            .collect();
        if unwrapped.contains(&saved_cwd_str) {
            saw_saved_cwd = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        saw_saved_cwd,
        "restored tab PTY must launch at saved cwd '{saved_cwd_str}'; screen was:\n{}",
        work_sess.viewport_plain_text().unwrap_or_default()
    );

    // --- Abnormal exit (exit 42) keeps tab & buffer; RestartTab preserves buffer + appends divider + respawns at saved cwd ---
    mgr2.spawn_custom_command_in_tab(
        &work_tab_id,
        Some("/bin/sh".to_string()),
        vec![
            "-c".to_string(),
            "printf 'BEFORE_RESTART_MARKER\\n'; exit 42".to_string(),
        ],
        Some(saved_cwd.clone()),
    )
    .expect("spawn abnormal-exit command");

    let exited_ctrl = recv_control_until(&mut out2, Duration::from_secs(5), |c| {
        matches!(c, ServerControl::TabExited { tab_id, .. } if tab_id == &work_tab_id)
    })
    .await
    .expect("must receive TabExited for abnormal exit");
    assert_eq!(
        exited_ctrl,
        ServerControl::TabExited {
            tab_id: work_tab_id.clone(),
            code: 42,
            signal: None,
            auto_closed: false,
        }
    );

    let (_, tabs_after_exit, _) = mgr2.workspaces_snapshot();
    assert_eq!(tabs_after_exit.len(), 1, "abnormal exit must keep tab");
    assert_eq!(
        tabs_after_exit[0].exit_state,
        TabExitState::ExitedAbnormal {
            code: 42,
            signal: None
        }
    );
    let pre_restart_text = work_sess.viewport_plain_text().unwrap();
    assert!(
        pre_restart_text.contains("BEFORE_RESTART_MARKER"),
        "drained output before exit 42 must be preserved in terminal; got:\n{pre_restart_text}"
    );

    // Send RestartTab -> preserves buffer, appends divider, respawns live PTY at saved cwd.
    mgr2.process_client_control(
        cid2,
        ClientControl::RestartTab {
            tab_id: work_tab_id.clone(),
        },
    )
    .await
    .unwrap();

    let (_, tabs_after_restart, _) = mgr2.workspaces_snapshot();
    assert_eq!(tabs_after_restart[0].exit_state, TabExitState::Running);

    mgr2.process_client_frame(
        cid2,
        WireFrame::PtyInput {
            tab_id: work_tab_id.clone(),
            data: Bytes::from_static(b"echo AFTER_RESTART_ALIVE; pwd\n"),
        },
    )
    .await
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut final_text = String::new();
    while Instant::now() < deadline {
        final_text = work_sess.viewport_plain_text().unwrap_or_default();
        if final_text.contains("BEFORE_RESTART_MARKER")
            && final_text.contains("--- Process restarted ---")
            && final_text.contains("AFTER_RESTART_ALIVE")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        final_text.contains("BEFORE_RESTART_MARKER"),
        "RestartTab must preserve prior buffer; got:\n{final_text}"
    );
    assert!(
        final_text.contains("--- Process restarted ---"),
        "RestartTab must insert restart divider; got:\n{final_text}"
    );
    assert!(
        final_text.contains("AFTER_RESTART_ALIVE"),
        "restarted PTY must accept commands; got:\n{final_text}"
    );

    mgr2.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_local_ipc_security_admin_cmds_and_config_hot_reload() {
    let tmp = TempDirGuard::new("ipc-hotreload");
    let mut opts = tmp.opts();
    opts.watch_config = true;
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\ntheme = \"Catppuccin Mocha\"\n[remote]\nenabled = false\npassword = \"initial-strong-password-123\"\n",
    )
    .unwrap();

    let mgr = ServerManager::new(opts.clone()).expect("create server manager");
    let server_mgr = Arc::clone(&mgr);
    let server_opts = opts.clone();
    let server_task = tokio::spawn(async move {
        run_server_with_manager(server_mgr, server_opts).await
    });

    // Wait until local IPC socket is accepting connections.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !is_local_server_running(&opts.state_dir) {
        assert!(
            Instant::now() < deadline,
            "local IPC server failed to become ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Verify Unix 0700 parent dir & 0600 socket permissions + flock single-instance lock.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sock_path = dorat_core::local_ipc_endpoint(&opts.state_dir);
        let parent_mode = std::fs::metadata(sock_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let sock_mode = std::fs::metadata(&sock_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent_mode, 0o700, "IPC parent dir must be 0o700");
        assert_eq!(sock_mode, 0o600, "IPC socket must be 0o600");

        let dup_mgr = ServerManager::new(opts.clone()).unwrap();
        let dup_res = run_server_with_manager(dup_mgr, opts.clone()).await;
        assert!(
            matches!(dup_res, Err(ServerError::AlreadyRunning)),
            "second server on same state_dir must fail with AlreadyRunning; got {dup_res:?}"
        );
    }

    // QueryServerStatus over real local IPC socket.
    let status_reply = send_server_admin_cmd(&opts.state_dir, ClientControl::QueryServerStatus)
        .await
        .expect("QueryServerStatus over IPC");
    assert!(matches!(
        status_reply,
        ServerControl::ServerStatusReport { pid, .. } if pid == std::process::id()
    ));

    // Register a remote client (completing Hello) and verify config.toml password rotation hot-reload kicks it!
    let (remote_id, mut remote_out) = mgr.register_client(false, Some("sess-1".to_string()));
    mgr.process_client_control(
        remote_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::Web,
            vt_build_id: Some("web-xterm".to_string()),
            supports_snapshot: false,
            dark: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut remote_out);
    assert_eq!(mgr.status_snapshot().remote_clients, 1);

    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\ntheme = \"Dracula\"\n[remote]\nenabled = false\npassword = \"rotated-strong-password-456\"\n",
    )
    .unwrap();

    // Wait for notify 200ms debounced hot-reload to kick the remote client & update AuthGuard.
    let kick_res = tokio::time::timeout(Duration::from_secs(3), remote_out.next_frame()).await;
    assert!(
        matches!(kick_res, Ok(None)),
        "password rotation via config.toml hot-reload must immediately disconnect remote clients; got {kick_res:?}"
    );
    assert_eq!(mgr.status_snapshot().remote_clients, 0);
    assert_eq!(
        mgr.auth_guard()
            .verify_password("127.0.0.1".parse().unwrap(), "rotated-strong-password-456"),
        dorat_core::security::AuthResult::Allowed
    );

    // Also verify atomic rename via `update_config_in_place` triggers hot-reload cleanly.
    dorat_core::config::update_config_in_place(
        &opts.config_path,
        dorat_core::config::ConfigPatch::Theme("Nord".to_string()),
    )
    .expect("atomic update_config_in_place");
    let deadline = Instant::now() + Duration::from_secs(3);
    while mgr.config().theme != "Nord" {
        assert!(
            Instant::now() < deadline,
            "atomic config rename must trigger hot-reload; current theme = {}",
            mgr.config().theme
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Cleanly stop server over local IPC via ShutdownServer admin command.
    let stop_reply = send_server_admin_cmd(&opts.state_dir, ClientControl::ShutdownServer)
        .await
        .expect("ShutdownServer over IPC");
    assert!(matches!(stop_reply, ServerControl::Pong { .. }));

    let server_res = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server task should exit promptly")
        .expect("server task join");
    assert!(server_res.is_ok(), "server exited with error: {server_res:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_continuation_overflow_retry_write_pty_and_clean_exit_zero() {
    let tmp = TempDirGuard::new("cont-overflow-exit0");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    let (cid, mut out) = mgr.register_client(true, None);
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();
    let tab = mgr.tab_session(&tab_id).unwrap();

    // Disable TTY echo and silence output so DA1 replies do not echo back into our mid-CSI test.
    mgr.spawn_custom_command_in_tab(
        &tab_id,
        Some("/bin/sh".to_string()),
        vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
        None,
    )
    .expect("spawn silent no-echo sleep command");
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = drain_available_frames(&mut out);

    // 1. Verify WRITE_PTY callback routes through non-blocking per-tab writer queue (DA1 query).
    let mut tap = tab.install_pty_write_tap();
    mgr.inject_tab_output(&tab_id, b"\x1b[c".to_vec());
    let da1_reply = tokio::time::timeout(Duration::from_secs(1), tap.recv())
        .await
        .expect("DA1 reply must arrive via per-tab writer queue without deadlock")
        .expect("tap open");
    assert!(
        da1_reply.starts_with(b"\x1b[?"),
        "expected DA1 reply starting with CSI ?, got {:?}",
        String::from_utf8_lossy(&da1_reply)
    );

    // 2. ContinuationOverflow -> waits for VT ground (< 500ms) -> retries & succeeds with Ready!
    tab.set_continuation_max_bytes(4).unwrap();
    mgr.inject_tab_output(&tab_id, b"\x1b[38;2;10;20;30".to_vec());
    assert!(!tab.is_vt_ground(), "terminal should be mid-CSI");

    let mgr_unblock = Arc::clone(&mgr);
    let tab_id_unblock = tab_id.clone();
    let unblock_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        mgr_unblock.inject_tab_output(&tab_id_unblock, b"m".to_vec());
    });

    mgr.process_client_control(
        cid,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            reason: None,
        },
    )
    .await
    .unwrap();
    unblock_task.await.unwrap();
    let frames_retry = drain_available_frames(&mut out);
    assert!(
        frames_retry.iter().any(|f| matches!(
            f,
            WireFrame::SnapshotChunk {
                phase: SnapshotPhase::Ready,
                ..
            }
        )),
        "ContinuationOverflow ground-wait retry must succeed with SnapshotPhase::Ready"
    );

    // 3. ContinuationOverflow without returning to ground within 500ms -> falls back to FormatterSync!
    mgr.inject_tab_output(&tab_id, b"\x1b[38;2;10;20;30".to_vec());
    assert!(!tab.is_vt_ground());

    let started = Instant::now();
    mgr.process_client_control(
        cid,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            reason: None,
        },
    )
    .await
    .unwrap();
    let frames_fallback = drain_available_frames(&mut out);
    assert!(
        started.elapsed() >= Duration::from_millis(450),
        "must wait ~500ms for VT ground before falling back to FormatterSync (elapsed={:?}, is_ground={}, frames={:?})",
        started.elapsed(),
        tab.is_vt_ground(),
        frames_fallback
    );
    assert!(
        frames_fallback
            .iter()
            .any(|f| matches!(f, WireFrame::FormatterSync { .. })),
        "ContinuationOverflow timeout must fall back to FormatterSync; got {frames_fallback:?}"
    );
    // Terminate the CSI and restore default continuation limit.
    mgr.inject_tab_output(&tab_id, b"m".to_vec());
    tab.set_continuation_max_bytes(CONTINUATION_MAX_BYTES).unwrap();

    // 4. Clean exit 0 in unnamed workspace's last tab auto-closes tab AND deletes unnamed workspace (1A).
    mgr.spawn_custom_command_in_tab(
        &tab_id,
        Some("/bin/sh".to_string()),
        vec!["-c".to_string(), "printf 'CLEAN_EXIT_DRAIN\\n'; exit 0".to_string()],
        None,
    )
    .expect("spawn clean exit 0 command");

    let exited = recv_control_until(&mut out, Duration::from_secs(5), |c| {
        matches!(c, ServerControl::TabExited { tab_id: tid, .. } if tid == &tab_id)
    })
    .await
    .expect("must receive TabExited for clean exit 0");
    assert_eq!(
        exited,
        ServerControl::TabExited {
            tab_id: tab_id.clone(),
            code: 0,
            signal: None,
            auto_closed: true,
        }
    );
    let (wss_after, tabs_after, _) = mgr.workspaces_snapshot();
    assert!(
        wss_after.is_empty() && tabs_after.is_empty(),
        "unnamed workspace must auto-delete when its last tab exits 0"
    );

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_admin_cmd_immune_to_concurrent_broadcasts_and_requires_hello_for_session_ops() {
    let tmp = TempDirGuard::new("admin-pre-hello");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let mgr = ServerManager::new(opts.clone()).expect("create server manager");
    let server_mgr = Arc::clone(&mgr);
    let server_opts = opts.clone();
    let server_task =
        tokio::spawn(async move { run_server_with_manager(server_mgr, server_opts).await });

    let deadline = Instant::now() + Duration::from_secs(5);
    while !is_local_server_running(&opts.state_dir) {
        assert!(Instant::now() < deadline, "local IPC server not ready");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Create one live tab via a temporary desktop client, then disconnect so NO GUI is connected.
    let (seed_id, mut seed_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        seed_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut seed_out);
    let (_, tabs, _) = mgr.workspaces_snapshot();
    assert_eq!(tabs.len(), 1);
    let tab_id = tabs[0].id.clone();
    mgr.disconnect_client(seed_id);

    // Silence shell echo so we can verify rejected PtyInput writes nothing.
    mgr.spawn_custom_command_in_tab(
        &tab_id,
        Some("/bin/sh".to_string()),
        vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
        None,
    )
    .expect("spawn silent sleep");
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 1. Concurrent storm continuously triggering broadcast_state_snapshot (title changes) + TabAttention/Bell.
    let storm_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let storm_stop_clone = Arc::clone(&storm_stop);
    let storm_mgr = Arc::clone(&mgr);
    let storm_tab_id = tab_id.clone();
    let storm_task = tokio::spawn(async move {
        let mut seq = 0u64;
        while !storm_stop_clone.load(std::sync::atomic::Ordering::Relaxed) {
            seq = seq.wrapping_add(1);
            storm_mgr.inject_tab_output(
                &storm_tab_id,
                format!("\x1b]2;storm-title-{seq}\x07\x07").into_bytes(),
            );
            tokio::task::yield_now().await;
        }
    });

    // Execute 100 consecutive QueryServerStatus + RequestNewLocalWindow admin commands during storm.
    for i in 0..100 {
        let status = send_server_admin_cmd(&opts.state_dir, ClientControl::QueryServerStatus)
            .await
            .unwrap_or_else(|e| panic!("QueryServerStatus #{i} failed under broadcast storm: {e}"));
        match status {
            ServerControl::ServerStatusReport {
                local_clients,
                remote_clients,
                ..
            } => {
                assert_eq!(
                    local_clients, 0,
                    "iteration {i}: transient admin connection must NOT inflate local_clients when no GUI is connected"
                );
                assert_eq!(remote_clients, 0);
            }
            other => panic!("iteration {i}: expected ServerStatusReport, got {other:?}"),
        }

        let new_win =
            send_server_admin_cmd(&opts.state_dir, ClientControl::RequestNewLocalWindow)
                .await
                .unwrap_or_else(|e| {
                    panic!("RequestNewLocalWindow #{i} failed under broadcast storm: {e}")
                });
        assert!(
            matches!(new_win, ServerControl::Error { ref code, .. } if code == "no_local_gui"),
            "iteration {i}: expected no_local_gui Error (never a leaked broadcast), got {new_win:?}"
        );
    }

    storm_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    storm_task.await.unwrap();

    // 2. Pre-Hello transient connection must NOT steal DesktopNotification from a real GUI client.
    let (gui_id, mut gui_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        gui_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut gui_out);

    let (transient_id, mut transient_out) = mgr.register_client(true, None);
    assert!(transient_id > gui_id);
    mgr.inject_tab_output(&tab_id, b"\x1b]9;Build finished\x07".to_vec());
    let gui_ctrls = extract_controls(&drain_available_frames(&mut gui_out));
    let transient_ctrls = extract_controls(&drain_available_frames(&mut transient_out));
    assert!(
        gui_ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::DesktopNotification { body, .. } if body.contains("Build finished"))),
        "real GUI client must receive DesktopNotification; got {gui_ctrls:?}"
    );
    assert!(
        transient_ctrls.is_empty(),
        "pre-Hello transient connection must NOT receive broadcasts or notifications; got {transient_ctrls:?}"
    );
    mgr.disconnect_client(transient_id);
    mgr.disconnect_client(gui_id);

    // 3. Skipping Hello must reject session operations (CreateWorkspace, ListState, PtyInput) with hello_required!
    let tab = mgr.tab_session(&tab_id).unwrap();
    let mut tap = tab.install_pty_write_tap();
    let (ws_before, _, _) = mgr.workspaces_snapshot();

    let (unauthed_local, mut unauthed_local_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        unauthed_local,
        ClientControl::CreateWorkspace {
            name: Some("Sneaky".to_string()),
            color: String::new(),
            icon: String::new(),
            cwd: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
        },
    )
    .await
    .unwrap();
    mgr.process_client_frame(
        unauthed_local,
        WireFrame::PtyInput {
            tab_id: tab_id.clone(),
            data: Bytes::from_static(b"echo PWNED\n"),
        },
    )
    .await
    .unwrap();
    mgr.process_client_control(unauthed_local, ClientControl::ListState)
        .await
        .unwrap();

    let rejected_local = extract_controls(&drain_available_frames(&mut unauthed_local_out));
    let hello_req_count = rejected_local
        .iter()
        .filter(|c| matches!(c, ServerControl::Error { code, .. } if code == "hello_required"))
        .count();
    assert_eq!(
        hello_req_count, 3,
        "CreateWorkspace, PtyInput, and ListState before Hello must all return hello_required; got {rejected_local:?}"
    );
    let (ws_after, _, _) = mgr.workspaces_snapshot();
    assert_eq!(
        ws_after.len(),
        ws_before.len(),
        "pre-Hello CreateWorkspace must not mutate workspaces"
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        tap.try_recv().is_err(),
        "pre-Hello PtyInput must not reach PTY writer queue"
    );

    // Remote client skipping Hello is also rejected for admin commands like QueryServerStatus / ShutdownServer.
    let (unauthed_remote, mut unauthed_remote_out) =
        mgr.register_client(false, Some("tok-r".to_string()));
    mgr.process_client_control(unauthed_remote, ClientControl::QueryServerStatus)
        .await
        .unwrap();
    mgr.process_client_control(unauthed_remote, ClientControl::ShutdownServer)
        .await
        .unwrap();
    let rejected_remote = extract_controls(&drain_available_frames(&mut unauthed_remote_out));
    assert_eq!(
        rejected_remote
            .iter()
            .filter(|c| matches!(c, ServerControl::Error { code, .. } if code == "hello_required"))
            .count(),
        2,
        "pre-Hello remote admin commands must return hello_required; got {rejected_remote:?}"
    );
    assert!(!mgr.is_shutting_down());

    mgr.disconnect_client(unauthed_local);
    mgr.disconnect_client(unauthed_remote);

    let stop = send_server_admin_cmd(&opts.state_dir, ClientControl::ShutdownServer)
        .await
        .expect("ShutdownServer");
    assert!(matches!(stop, ServerControl::Pong { .. }));
    let res = tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server exit timeout")
        .expect("server join");
    assert!(res.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_external_theme_file_hot_reload_updates_terminal_colors() {
    let tmp = TempDirGuard::new("theme-hotreload");
    let mut opts = tmp.opts();
    opts.watch_config = true;

    let themes_dir = tmp.path.join("themes");
    std::fs::create_dir_all(&themes_dir).unwrap();
    let named_theme_path = themes_dir.join("LiveCustom");
    std::fs::write(
        &named_theme_path,
        "background = #112233\nforeground = #ddeeff\n",
    )
    .unwrap();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\ntheme = \"LiveCustom\"\n",
    )
    .unwrap();

    let mgr = ServerManager::new(opts.clone()).expect("create server manager");
    mgr.start_background_services().await;

    let (cid, mut out) = mgr.register_client(true, None);
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();
    let tab = mgr.tab_session(&tab_id).unwrap();

    mgr.spawn_custom_command_in_tab(
        &tab_id,
        Some("/bin/sh".to_string()),
        vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
        None,
    )
    .expect("spawn silent sleep");
    tokio::time::sleep(Duration::from_millis(60)).await;

    let mut tap = tab.install_pty_write_tap();

    // Helper: query OSC 11 background color via libghostty-vt WRITE_PTY tap.
    async fn query_bg(
        mgr: &ServerManager,
        tab_id: &str,
        tap: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    ) -> String {
        while tap.try_recv().is_ok() {}
        mgr.inject_tab_output(tab_id, b"\x1b]11;?\x07".to_vec());
        let reply = tokio::time::timeout(Duration::from_secs(1), tap.recv())
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        String::from_utf8_lossy(&reply).into_owned()
    }

    // 1. Initial external theme loaded (#112233 -> rgb:1111/2222/3333).
    let initial_bg = query_bg(&mgr, &tab_id, &mut tap).await;
    assert!(
        initial_bg.contains("1111/2222/3333"),
        "expected initial OSC 11 bg rgb:1111/2222/3333, got {initial_bg:?}"
    );

    // 2. Edit named external theme file in place WITHOUT touching config.toml -> 200ms debounced hot-reload!
    std::fs::write(
        &named_theme_path,
        "background = #445566\nforeground = #ffffff\n",
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut updated_bg = String::new();
    while Instant::now() < deadline {
        updated_bg = query_bg(&mgr, &tab_id, &mut tap).await;
        if updated_bg.contains("4444/5555/6666") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        updated_bg.contains("4444/5555/6666"),
        "editing external theme file must hot-reload server VT colors; last OSC 11 = {updated_bg:?}"
    );

    // 3. Switch config.toml to an absolute-path theme file, then atomically replace + edit it!
    let abs_dir = tmp.path.join("external_themes");
    std::fs::create_dir_all(&abs_dir).unwrap();
    let abs_theme_path = abs_dir.join("abs.theme");
    std::fs::write(&abs_theme_path, "background = #123456\nforeground = #eeeeee\n").unwrap();
    let abs_theme_str = abs_theme_path.to_string_lossy().replace('\\', "\\\\");
    std::fs::write(
        &opts.config_path,
        format!("shell = \"/bin/sh\"\ntheme = \"{abs_theme_str}\"\n"),
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut abs_bg = String::new();
    while Instant::now() < deadline {
        abs_bg = query_bg(&mgr, &tab_id, &mut tap).await;
        if abs_bg.contains("1212/3434/5656") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        abs_bg.contains("1212/3434/5656"),
        "switching to absolute theme file must reload VT colors; last OSC 11 = {abs_bg:?}"
    );

    // Atomically replace the absolute theme file (new inode!) -> watcher must reload and re-attach!
    let tmp_swap = abs_dir.join("abs.theme.tmp");
    std::fs::write(&tmp_swap, "background = #789abc\nforeground = #000000\n").unwrap();
    std::fs::rename(&tmp_swap, &abs_theme_path).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut swapped_bg = String::new();
    while Instant::now() < deadline {
        swapped_bg = query_bg(&mgr, &tab_id, &mut tap).await;
        if swapped_bg.contains("7878/9a9a/bcbc") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        swapped_bg.contains("7878/9a9a/bcbc"),
        "atomic replacement of absolute external theme must hot-reload VT colors; last OSC 11 = {swapped_bg:?}"
    );

    mgr.shutdown();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unix_ipc_rejects_symlink_parent_dir() {
    let tmp = TempDirGuard::new("symlink-ipc");
    let opts = tmp.opts();
    std::fs::create_dir_all(&opts.state_dir).unwrap();
    let decoy = tmp.path.join("decoy_dir");
    std::fs::create_dir_all(&decoy).unwrap();

    let sock_path = dorat_core::local_ipc_endpoint(&opts.state_dir);
    let sock_parent = sock_path.parent().unwrap();
    std::os::unix::fs::symlink(&decoy, sock_parent).expect("create symlink IPC parent");

    let mgr = ServerManager::new(opts.clone()).expect("create server manager");
    let res = run_server_with_manager(mgr, opts).await;
    assert!(
        matches!(res, Err(ServerError::Io(ref e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
        "Unix server must reject symlink IPC parent directory with PermissionDenied, got {res:?}"
    );
}

#[tokio::test]
async fn test_client_sender_burst_per_tab_backpressure_and_initial_sync_bypass() {
    // 1. Burst of 1,000 tiny PtyOutput frames enqueues without eviction while preserving
    //    strictly contiguous wire `seq` numbers (1..=1000).
    let (sender, mut outbound) = create_client_outbound();
    for seq in 1..=1000u64 {
        let frame = WireFrame::PtyOutput {
            tab_id: "tab-burst".to_string(),
            seq,
            data: Bytes::from(format!("line-{seq:04}\n")),
        };
        assert!(
            sender.enqueue_high_prio(frame, Some("tab-burst")),
            "burst frame {seq} must enqueue without eviction"
        );
    }
    assert!(!sender.is_evicted());
    assert!(!outbound.is_evicted());

    let mut expected_seq = 1u64;
    while let Some(frame) = outbound.try_next_frame() {
        match frame {
            WireFrame::PtyOutput { tab_id, seq, .. } => {
                assert_eq!(tab_id, "tab-burst");
                assert_eq!(
                    seq, expected_seq,
                    "wire seq must remain strictly contiguous without merging across SeqEventRing"
                );
                expected_seq += 1;
            }
            other => panic!("unexpected frame during burst drain: {other:?}"),
        }
    }
    assert_eq!(expected_seq, 1001, "all 1,000 tiny PtyOutput frames must be delivered");

    // 2. Initial sync bypass: SnapshotChunk (Ready) and FormatterSync exceeding live `max_bytes`
    //    must NOT evict and must NOT count against live `high_prio_bytes`.
    let (sync_sender, mut sync_out) = create_client_outbound_with_limits(16, 1024);
    let big_formatter = WireFrame::FormatterSync {
        tab_id: "tab-wide".to_string(),
        sync_id: 1,
        seq: 10,
        cols: 200,
        rows: 60,
        data: Bytes::from(vec![b'X'; 8192]),
    };
    assert!(
        sync_sender.enqueue_formatter_sync("tab-wide", big_formatter),
        "FormatterSync > max_bytes must bypass live-stream byte eviction"
    );
    assert!(!sync_out.is_evicted());
    assert_eq!(
        sync_out.high_prio_bytes(),
        0,
        "initial sync frame must not inflate live high_prio_bytes"
    );

    let big_ready = WireFrame::SnapshotChunk {
        tab_id: "tab-snap".to_string(),
        sync_id: 2,
        snapshot_seq: 20,
        phase: SnapshotPhase::Ready,
        data: Bytes::from(vec![b'Y'; 8192]),
    };
    assert!(
        sync_sender.enqueue_high_prio(big_ready, Some("tab-snap")),
        "SnapshotChunk > max_bytes must bypass live-stream byte eviction"
    );
    assert!(!sync_out.is_evicted());
    assert_eq!(sync_out.high_prio_bytes(), 0);

    // Subsequent live output still succeeds because initial sync didn't poison live byte quota.
    assert!(sync_sender.enqueue_high_prio(
        WireFrame::PtyOutput {
            tab_id: "tab-wide".to_string(),
            seq: 11,
            data: Bytes::from_static(b"ok\n"),
        },
        Some("tab-wide"),
    ));
    assert!(!sync_out.is_evicted());
    assert_eq!(drain_available_frames(&mut sync_out).len(), 3);

    // 3. Per-tab backpressure: noisy tab overflow drops ONLY that tab and emits
    //    ResyncRequired { tab_id: "tab-noisy" }, leaving healthy tab and connection alive.
    let (bp_sender, mut bp_out) = create_client_outbound_with_limits(8, 4096);
    for seq in 1..=2u64 {
        assert!(bp_sender.enqueue_high_prio(
            WireFrame::PtyOutput {
                tab_id: "tab-healthy".to_string(),
                seq,
                data: Bytes::from_static(b"keep\n"),
            },
            Some("tab-healthy"),
        ));
    }
    for seq in 1..=6u64 {
        assert!(bp_sender.enqueue_high_prio(
            WireFrame::PtyOutput {
                tab_id: "tab-noisy".to_string(),
                seq,
                data: Bytes::from_static(b"noise\n"),
            },
            Some("tab-noisy"),
        ));
    }
    // 7th noisy frame overflows 8-frame cap -> sheds tab-noisy ONLY.
    assert!(
        !bp_sender.enqueue_high_prio(
            WireFrame::PtyOutput {
                tab_id: "tab-noisy".to_string(),
                seq: 7,
                data: Bytes::from_static(b"overflow\n"),
            },
            Some("tab-noisy"),
        ),
        "overflowing noisy tab must return false to unsubscribe"
    );
    assert!(
        !bp_out.is_evicted(),
        "per-tab backpressure must NOT evict entire client connection"
    );
    assert!(bp_sender.is_tab_lagged("tab-noisy"));
    assert!(!bp_sender.is_tab_lagged("tab-healthy"));

    // Healthy tab continues receiving live output.
    assert!(bp_sender.enqueue_high_prio(
        WireFrame::PtyOutput {
            tab_id: "tab-healthy".to_string(),
            seq: 3,
            data: Bytes::from_static(b"still-alive\n"),
        },
        Some("tab-healthy"),
    ));

    let drained = drain_available_frames(&mut bp_out);
    let healthy_seqs: Vec<u64> = drained
        .iter()
        .filter_map(|f| match f {
            WireFrame::PtyOutput { tab_id, seq, .. } if tab_id == "tab-healthy" => Some(*seq),
            _ => None,
        })
        .collect();
    assert_eq!(healthy_seqs, vec![1, 2, 3]);
    assert!(
        !drained
            .iter()
            .any(|f| matches!(f, WireFrame::PtyOutput { tab_id, .. } if tab_id == "tab-noisy")),
        "queued noisy-tab PtyOutput frames must be dropped on per-tab shed"
    );
    assert!(
        extract_controls(&drained).iter().any(|c| matches!(
            c,
            ServerControl::ResyncRequired { tab_id, .. } if tab_id == "tab-noisy"
        )),
        "per-tab shed must enqueue ResyncRequired for tab-noisy"
    );

    // Control frames exceeding limits after shedding live output DO evict connection.
    for i in 0..10u64 {
        bp_sender.enqueue_control(&ServerControl::Pong { nonce: i });
    }
    assert!(bp_out.is_evicted());
    let close_ctrl = bp_out.next_frame().await.expect("eviction closing frame");
    assert!(matches!(
        close_ctrl.parse_server_control().unwrap(),
        Some(ServerControl::ResyncRequired { .. })
    ));
    assert!(bp_out.next_frame().await.is_none());

    // 4. `enqueue_catchup_frames` checks actual remaining headroom without evicting.
    let (cu_sender, mut cu_out) = create_client_outbound_with_limits(6, 512);
    for seq in 1..=4u64 {
        assert!(cu_sender.enqueue_high_prio(
            WireFrame::PtyOutput {
                tab_id: "tab-other".to_string(),
                seq,
                data: Bytes::from_static(b"a"),
            },
            Some("tab-other"),
        ));
    }
    let too_many: Vec<WireFrame> = (1..=3u64)
        .map(|seq| WireFrame::PtyOutput {
            tab_id: "tab-cu".to_string(),
            seq,
            data: Bytes::from_static(b"b"),
        })
        .collect();
    assert!(
        !cu_sender.enqueue_catchup_frames("tab-cu", too_many),
        "catchup exceeding actual remaining frame headroom (2) must return false"
    );
    assert!(
        !cu_out.is_evicted(),
        "rejected catchup must NOT evict the client"
    );
    assert_eq!(cu_out.high_prio_len(), 4);

    let fits: Vec<WireFrame> = (1..=2u64)
        .map(|seq| WireFrame::PtyOutput {
            tab_id: "tab-cu".to_string(),
            seq,
            data: Bytes::from_static(b"b"),
        })
        .collect();
    assert!(cu_sender.enqueue_catchup_frames("tab-cu", fits));
    assert_eq!(drain_available_frames(&mut cu_out).len(), 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_client_outbound_fairly_interleaves_history_under_continuous_output() {
    let tmp = TempDirGuard::new("fair-history-interleave");
    let opts = tmp.opts();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\nscrollback_max_bytes = 4194304\n",
    )
    .unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    let (cid, mut out) = mgr.register_client(true, None);
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);
    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();

    // Populate scrollback so FramedSnapshot produces multiple HistoryRecord chunks.
    let mut batch = Vec::with_capacity(64 * 1024);
    for i in 0..4_000u32 {
        batch.extend_from_slice(
            format!("\x1b[38;5;{}mhist-{i:05}-0123456789abcdef0123456789abcdef\r\n", (i % 200) + 16)
                .as_bytes(),
        );
        if batch.len() >= 32 * 1024 {
            mgr.inject_tab_output(&tab_id, std::mem::take(&mut batch));
        }
    }
    if !batch.is_empty() {
        mgr.inject_tab_output(&tab_id, batch);
    }

    mgr.process_client_control(
        cid,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            reason: None,
        },
    )
    .await
    .unwrap();

    let initial_chunks = out.pending_history_chunks();
    assert!(
        initial_chunks >= 3,
        "expected >= 3 pending history chunks, got {initial_chunks}"
    );
    assert!(mgr.snapshot_budget().used_bytes() > 0);

    // First frame must be SnapshotPhase::Ready.
    let first = out.try_next_frame().expect("expected SnapshotPhase::Ready");
    assert!(matches!(
        first,
        WireFrame::SnapshotChunk {
            phase: SnapshotPhase::Ready,
            ..
        }
    ));

    // Continuously keep `high_prio` non-empty while draining and verify history is never starved.
    let mut live_seen = 0usize;
    let mut history_records_seen = 0usize;
    let mut saw_finish = false;
    let mut consecutive_live = 0usize;
    let mut max_consecutive_live = 0usize;
    let mut seq_counter = 0u64;
    let max_steps = (initial_chunks + 4) * (HISTORY_INTERLEAVE_INTERVAL + 2);

    for _ in 0..max_steps {
        while out.high_prio_len() < 2 {
            seq_counter += 1;
            mgr.inject_tab_output(&tab_id, format!("stream-{seq_counter}\n").into_bytes());
        }
        let frame = out
            .try_next_frame()
            .expect("outbound must always yield a frame while high_prio is non-empty");
        match frame {
            WireFrame::SnapshotChunk {
                phase: SnapshotPhase::HistoryRecord,
                ..
            } => {
                history_records_seen += 1;
                consecutive_live = 0;
            }
            WireFrame::SnapshotChunk {
                phase: SnapshotPhase::Finish,
                ..
            } => {
                saw_finish = true;
                break;
            }
            _ => {
                live_seen += 1;
                consecutive_live += 1;
                max_consecutive_live = max_consecutive_live.max(consecutive_live);
            }
        }
    }

    assert!(
        saw_finish,
        "HistoryCursor must complete with Finish even under continuous high_prio output"
    );
    assert_eq!(history_records_seen, initial_chunks);
    assert!(live_seen >= HISTORY_INTERLEAVE_INTERVAL);
    assert!(
        max_consecutive_live <= HISTORY_INTERLEAVE_INTERVAL,
        "high_prio must never exceed K={HISTORY_INTERLEAVE_INTERVAL} consecutive frames while history is pending (saw {max_consecutive_live})"
    );
    assert!(!out.is_evicted());
    assert_eq!(
        mgr.snapshot_budget().used_bytes(),
        0,
        "SnapshotBudgetLease must be released once Finish is emitted"
    );

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_welcome_server_instance_id_unique_per_manager() {
    let tmp1 = TempDirGuard::new("inst-id-1");
    let tmp2 = TempDirGuard::new("inst-id-2");
    std::fs::write(&tmp1.opts().config_path, "shell = \"/bin/sh\"\n").unwrap();
    std::fs::write(&tmp2.opts().config_path, "shell = \"/bin/sh\"\n").unwrap();

    let mgr1 = ServerManager::new(tmp1.opts()).expect("create server manager 1");
    let mgr2 = ServerManager::new(tmp2.opts()).expect("create server manager 2");

    assert_eq!(mgr1.server_instance_id().len(), 32);
    assert_eq!(mgr2.server_instance_id().len(), 32);
    assert!(
        mgr1.server_instance_id()
            .chars()
            .all(|c| c.is_ascii_hexdigit())
    );
    assert!(
        mgr2.server_instance_id()
            .chars()
            .all(|c| c.is_ascii_hexdigit())
    );
    assert_ne!(
        mgr1.server_instance_id(),
        mgr2.server_instance_id(),
        "each ServerManager instance must generate a unique random server_instance_id"
    );

    let (c1a, mut out1a) = mgr1.register_client(true, None);
    let (c1b, mut out1b) = mgr1.register_client(false, Some("tok".to_string()));
    let (c2, mut out2) = mgr2.register_client(true, None);

    for (mgr, cid, kind) in [
        (&mgr1, c1a, ClientKind::LocalDesktop),
        (&mgr1, c1b, ClientKind::Web),
        (&mgr2, c2, ClientKind::LocalDesktop),
    ] {
        mgr.process_client_control(
            cid,
            ClientControl::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: kind,
                vt_build_id: Some(vt_build_id().to_string()),
                supports_snapshot: true,
                dark: Some(true),
            },
        )
        .await
        .unwrap();
    }

    let extract_instance_id = |out: &mut ClientOutbound| -> String {
        extract_controls(&drain_available_frames(out))
            .into_iter()
            .find_map(|c| match c {
                ServerControl::Welcome {
                    server_instance_id, ..
                } => Some(server_instance_id),
                _ => None,
            })
            .expect("client must receive Welcome")
    };

    let id1a = extract_instance_id(&mut out1a);
    let id1b = extract_instance_id(&mut out1b);
    let id2 = extract_instance_id(&mut out2);

    assert_eq!(id1a, mgr1.server_instance_id());
    assert_eq!(id1b, mgr1.server_instance_id());
    assert_eq!(id2, mgr2.server_instance_id());
    assert_ne!(id1a, id2);

    mgr1.shutdown();
    mgr2.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_attach_tab_ordering_and_local_ipc_disconnect_eof() {
    let tmp = TempDirGuard::new("attach-order-ipc-eof");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    // 1. Verify handle_attach_tab delivers catchup frames strictly BEFORE PtyResizeEvent and TabResized.
    let (cid, mut out) = mgr.register_client(true, None);
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();
    mgr.spawn_custom_command_in_tab(
        &tab_id,
        Some("/bin/sh".to_string()),
        vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
        None,
    )
    .expect("spawn silent sleep");
    tokio::time::sleep(Duration::from_millis(60)).await;

    let tab = mgr.tab_session(&tab_id).unwrap();
    let base_seq = tab.current_seq();
    mgr.inject_tab_output(&tab_id, b"CATCHUP_ONE\n".to_vec());
    mgr.inject_tab_output(&tab_id, b"CATCHUP_TWO\n".to_vec());

    mgr.process_client_control(
        cid,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: Some(base_seq),
            prefer_snapshot: true,
            cols: Some(120),
            rows: Some(36),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            reason: Some(ResizeReason::DesktopTabSwitch),
        },
    )
    .await
    .unwrap();

    let frames = drain_available_frames(&mut out);
    let idx_c1 = frames
        .iter()
        .position(|f| matches!(f, WireFrame::PtyOutput { data, .. } if data.as_ref() == b"CATCHUP_ONE\n"))
        .expect("expected catchup PtyOutput CATCHUP_ONE");
    let idx_c2 = frames
        .iter()
        .position(|f| matches!(f, WireFrame::PtyOutput { data, .. } if data.as_ref() == b"CATCHUP_TWO\n"))
        .expect("expected catchup PtyOutput CATCHUP_TWO");
    let idx_pty_resize = frames
        .iter()
        .position(|f| {
            matches!(
                f,
                WireFrame::PtyResizeEvent {
                    cols: 120,
                    rows: 36,
                    ..
                }
            )
        })
        .expect("expected PtyResizeEvent 120x36");
    let idx_tab_resized = frames
        .iter()
        .position(|f| {
            matches!(
                f.parse_server_control().ok().flatten(),
                Some(ServerControl::TabResized {
                    cols: 120,
                    rows: 36,
                    ..
                })
            )
        })
        .expect("expected ServerControl::TabResized 120x36");

    assert!(
        idx_c1 < idx_c2 && idx_c2 < idx_pty_resize && idx_pty_resize < idx_tab_resized,
        "catchup frames must strictly precede PtyResizeEvent and TabResized; order was c1={idx_c1}, c2={idx_c2}, pty_resize={idx_pty_resize}, tab_resized={idx_tab_resized}"
    );

    // 2. Verify local IPC handle_client_connection watches writer_task and shuts down write half
    //    so a server-disconnected/evicted local client sees immediate EOF without stalling.
    let (server_side, client_side) = tokio::io::duplex(64 * 1024);
    let mgr_conn = Arc::clone(&mgr);
    let conn_task = tokio::spawn(async move {
        mgr_conn.handle_client_connection(server_side, true, None).await;
    });

    let (mut cli_reader, mut cli_writer) = tokio::io::split(client_side);
    let hello = WireFrame::client_control(&ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        client_kind: ClientKind::LocalDesktop,
        vt_build_id: Some(vt_build_id().to_string()),
        supports_snapshot: true,
        dark: Some(true),
    })
    .unwrap();
    write_ipc_frame(&mut cli_writer, &hello).await.unwrap();

    let welcome_frame = tokio::time::timeout(Duration::from_secs(2), read_ipc_frame(&mut cli_reader))
        .await
        .expect("welcome timeout")
        .expect("welcome io")
        .expect("welcome frame");
    let ipc_client_id = match welcome_frame.parse_server_control().unwrap() {
        Some(ServerControl::Welcome { client_id, .. }) => client_id,
        other => panic!("expected Welcome, got {other:?}"),
    };
    let _snap = tokio::time::timeout(Duration::from_secs(2), read_ipc_frame(&mut cli_reader))
        .await
        .expect("snapshot timeout")
        .expect("snapshot io")
        .expect("snapshot frame");

    // Disconnect from server side while client is idle (not sending anything).
    mgr.disconnect_client(ipc_client_id);

    let eof = tokio::time::timeout(Duration::from_millis(500), read_ipc_frame(&mut cli_reader))
        .await
        .expect("client must observe immediate EOF when writer_task closes")
        .expect("clean EOF io");
    assert!(eof.is_none(), "expected immediate EOF (None), got {eof:?}");

    tokio::time::timeout(Duration::from_millis(500), conn_task)
        .await
        .expect("handle_client_connection must exit promptly when writer_task ends")
        .expect("conn_task join");

    mgr.shutdown();
}
