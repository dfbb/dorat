use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use dorat_core::history_format::{
    encode_pty_output_wal_frame, read_checkpoint_file, read_wal_frames_and_repair,
};
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ResizeReason, ServerControl, SnapshotPhase,
    TabGridSize, WireFrame, read_ipc_frame, write_ipc_frame,
};
use dorat_core::workspace::{TabAgentStatus, TabExitState};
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
            history_dir: self.path.join("history"),
            attachment_dir: Some(self.path.join("paste")),
            install_signal_handlers: false,
            watch_config: false,
            enable_remote_http: false,
            enable_cloudflare_tunnel: false,
            ..ServerOpts::default()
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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
            workspace_id: ws_id.clone(),
            source_tab_id: None,
            cwd: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            custom_title: None,
            initial_command: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
    // Use a fresh clean tab3 (never sent Phase-2 `\x1b[I`/`\x1b[O` into `/bin/sh`, whose line
    // editor may asynchronously ring BEL and pre-set attention=true on tab1).
    mgr.inject_tab_output(&tab1_id, b"\x1b[?1004l".to_vec());
    mgr.process_client_control(
        client_a,
        ClientControl::CreateTab {
            workspace_id: ws_id,
            source_tab_id: None,
            cwd: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (_, tabs3, _) = mgr.workspaces_snapshot();
    let tab3_id = tabs3
        .iter()
        .find(|t| t.id != tab1_id && t.id != tab2_id)
        .unwrap()
        .id
        .clone();
    // Client A focuses tab3; then Client B focuses tab2 (making Client B the single most-recently-focused client!).
    mgr.process_client_control(
        client_a,
        ClientControl::SetFocus {
            tab_id: Some(tab3_id.clone()),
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

    // OSC 52 clipboard write on tab3 ("hello" == base64 "aGVsbG8="): ONLY Client A receives it!
    mgr.inject_tab_output(&tab3_id, b"\x1b]52;c;aGVsbG8=\x07".to_vec());
    let ctrls_a = extract_controls(&drain_available_frames(&mut out_a));
    let ctrls_b = extract_controls(&drain_available_frames(&mut out_b));
    assert!(
        ctrls_a.iter().any(|c| matches!(
            c,
            ServerControl::ClipboardWrite { tab_id, text } if tab_id == &tab3_id && text == "hello"
        )),
        "focused viewer of tab3 (Client A) must receive OSC 52 ClipboardWrite; got {ctrls_a:?}"
    );
    assert!(
        !ctrls_b
            .iter()
            .any(|c| matches!(c, ServerControl::ClipboardWrite { .. })),
        "client viewing tab2 (Client B) must NOT receive tab3's OSC 52 ClipboardWrite"
    );

    // OSC 9 DesktopNotification on tab3:
    // - TabAttention broadcasts to BOTH A and B
    // - DesktopNotification unicasts ONLY to single most-recently-focused client (Client B, even though viewing tab2!)
    mgr.inject_tab_output(&tab3_id, b"\x1b]9;Agent completed build\x07".to_vec());
    let ctrls_a = extract_controls(&drain_available_frames(&mut out_a));
    let ctrls_b = extract_controls(&drain_available_frames(&mut out_b));
    assert!(ctrls_a.iter().any(|c| matches!(
        c,
        ServerControl::TabAttention { tab_id, attention: true } if tab_id == &tab3_id
    )));
    assert!(ctrls_b.iter().any(|c| matches!(
        c,
        ServerControl::TabAttention { tab_id, attention: true } if tab_id == &tab3_id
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
                if tab_id == &tab3_id && body.contains("Agent completed build")
        )),
        "single most-recently-focused client (Client B) must receive tab3's DesktopNotification; got {ctrls_b:?}"
    );

    // Bell on tab2 (clean tab without Phase-2 mode-1004 shell BEL): broadcasts TabAttention to
    // all clients + unicasts DesktopNotification to single most-recently-focused target (Client B).
    mgr.inject_tab_output(&tab2_id, b"\x07".to_vec());
    let ctrls_a = extract_controls(&drain_available_frames(&mut out_a));
    let ctrls_b = extract_controls(&drain_available_frames(&mut out_b));
    assert!(ctrls_a.iter().any(|c| matches!(
        c,
        ServerControl::TabAttention { tab_id, attention: true } if tab_id == &tab2_id
    )));
    assert!(ctrls_b.iter().any(|c| matches!(
        c,
        ServerControl::TabAttention { tab_id, attention: true } if tab_id == &tab2_id
    )));
    assert!(
        !ctrls_a
            .iter()
            .any(|c| matches!(c, ServerControl::DesktopNotification { .. }))
    );
    assert!(ctrls_b.iter().any(|c| matches!(
        c,
        ServerControl::DesktopNotification { tab_id, .. } if tab_id == &tab2_id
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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
                supports_compression: false,
                initial_attach_size: None,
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
                custom_title: None,
                initial_command: None,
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
                custom_title: None,
                initial_command: None,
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

    // --- Server instance #2: restart recovery from history_dir/state.json ---
    let mgr2 = ServerManager::new(opts).expect("start server #2");
    let (wss, tabs, _) = mgr2.workspaces_snapshot();
    assert_eq!(
        wss.len(),
        3,
        "all 3 workspaces (initial unnamed + Work + EmptyNamed) must restore from state.json"
    );
    let restored_work = wss
        .iter()
        .find(|w| w.name.as_deref() == Some("Work"))
        .expect("Work workspace restored");
    let restored_empty = wss
        .iter()
        .find(|w| w.name.as_deref() == Some("EmptyNamed"))
        .expect("EmptyNamed workspace restored");
    let restored_unnamed = wss
        .iter()
        .find(|w| w.name.as_deref() == Some(dorat_core::workspace::DEFAULT_WORKSPACE_NAME))
        .expect("initial default workspace restored");
    assert_eq!(restored_work.tab_ids, vec![work_tab_id.clone()]);
    assert!(
        restored_empty.tab_ids.is_empty(),
        "empty named workspace MUST stay at 0 tabs (never spawn zombie shell)"
    );
    assert_eq!(restored_unnamed.tab_ids.len(), 1);
    assert_eq!(tabs.len(), 2);
    let restored_work_meta = tabs
        .iter()
        .find(|t| t.id == work_tab_id)
        .expect("Work tab metadata restored");
    assert_eq!(restored_work_meta.cwd.as_deref(), Some(saved_cwd_str.as_str()));

    let work_sess = mgr2.tab_session(&work_tab_id).unwrap();
    assert!(
        work_sess.is_dormant() && !work_sess.has_live_pty(),
        "restored tab must remain Dormant with no PTY spawned until AttachTab"
    );

    let (cid2, mut out2) = mgr2.register_client(true, None);
    mgr2.process_client_control(
        cid2,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out2);

    // Attach to wake the Dormant tab PTY at its saved cwd!
    mgr2.process_client_control(
        cid2,
        ClientControl::AttachTab {
            tab_id: work_tab_id.clone(),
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
    assert!(
        !work_sess.is_dormant() && work_sess.has_live_pty(),
        "AttachTab must wake dormant tab and spawn live PTY"
    );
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
    assert_eq!(tabs_after_exit.len(), 2, "abnormal exit must keep tab");
    let work_after_exit = tabs_after_exit
        .iter()
        .find(|t| t.id == work_tab_id)
        .expect("Work tab still present after abnormal exit");
    assert_eq!(
        work_after_exit.exit_state,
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
    let work_after_restart = tabs_after_restart
        .iter()
        .find(|t| t.id == work_tab_id)
        .expect("Work tab present after restart");
    assert_eq!(work_after_restart.exit_state, TabExitState::Running);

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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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

    // 4. Clean exit 0 in unnamed workspace's last tab auto-closes tab AND keeps 0-tab empty workspace (v2).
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
    assert_eq!(
        wss_after.len(),
        1,
        "unnamed workspace must be preserved in 0-tab empty state when its last tab exits 0"
    );
    assert!(wss_after[0].tab_ids.is_empty());
    assert!(tabs_after.is_empty());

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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
            custom_title: None,
            initial_command: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
    // Drain any pre-attach TabStatus notifications triggered by the 4,000-line high-output burst.
    let _ = drain_available_frames(&mut out);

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
                supports_compression: false,
                initial_attach_size: None,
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
            supports_compression: false,
            initial_attach_size: None,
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
        supports_compression: false,
        initial_attach_size: None,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_cold_start_restart_restores_all_workspaces_screen_history_alt_cursor_and_silent_replay()
{
    let tmp = TempDirGuard::new("v2-cold-restart");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let saved_cwd_raw = tmp.path.join("dev_workspace_dir");
    std::fs::create_dir_all(&saved_cwd_raw).unwrap();
    let saved_cwd = std::fs::canonicalize(&saved_cwd_raw).unwrap();
    let saved_cwd_str = saved_cwd.to_string_lossy().into_owned();

    let dev_ws_id: String;
    let dev_tab_id: String;
    let ckpt_seq: u64;

    {
        let mgr1 = ServerManager::new(opts.clone()).expect("start server #1");
        let (cid1, mut out1) = mgr1.register_client(true, None);
        mgr1.process_client_control(
            cid1,
            ClientControl::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: ClientKind::LocalDesktop,
                vt_build_id: Some(vt_build_id().to_string()),
                supports_snapshot: true,
                dark: Some(true),
                supports_compression: false,
                initial_attach_size: None,
            },
        )
        .await
        .unwrap();
        let _ = drain_available_frames(&mut out1);

        // Create named workspace "Dev" at 110x34.
        mgr1.process_client_control(
            cid1,
            ClientControl::CreateWorkspace {
                name: Some("Dev".to_string()),
                color: "#a6e3a1".to_string(),
                icon: "code".to_string(),
                cwd: Some(saved_cwd_str.clone()),
                cols: Some(110),
                rows: Some(34),
                cell_w_px: Some(8),
                cell_h_px: Some(16),
                custom_title: None,
                initial_command: None,
            },
        )
        .await
        .unwrap();

        let (wss, _, _) = mgr1.workspaces_snapshot();
        let dev_ws = wss
            .iter()
            .find(|w| w.name.as_deref() == Some("Dev"))
            .expect("Dev workspace created");
        dev_ws_id = dev_ws.id.clone();
        dev_tab_id = dev_ws.tab_ids[0].clone();

        // Create named workspace "EmptyBox" and close its only tab -> 0-tab empty workspace.
        mgr1.process_client_control(
            cid1,
            ClientControl::CreateWorkspace {
                name: Some("EmptyBox".to_string()),
                color: "#f9e2af".to_string(),
                icon: "folder".to_string(),
                cwd: None,
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
                custom_title: None,
                initial_command: None,
            },
        )
        .await
        .unwrap();
        let (wss2, _, _) = mgr1.workspaces_snapshot();
        let empty_tab_id = wss2
            .iter()
            .find(|w| w.name.as_deref() == Some("EmptyBox"))
            .unwrap()
            .tab_ids[0]
            .clone();
        mgr1.process_client_control(
            cid1,
            ClientControl::CloseTab {
                tab_id: empty_tab_id,
            },
        )
        .await
        .unwrap();

        // Silence Dev tab's shell so deterministic VT output controls exact cursor coordinates.
        mgr1.spawn_custom_command_in_tab(
            &dev_tab_id,
            Some("/bin/sh".to_string()),
            vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
            Some(saved_cwd.clone()),
        )
        .expect("spawn silent sleep");
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Attach to Dev so `active_workspace_id` becomes `dev_ws_id`.
        mgr1.process_client_control(
            cid1,
            ClientControl::AttachTab {
                tab_id: dev_tab_id.clone(),
                last_seq: None,
                prefer_snapshot: true,
                cols: Some(110),
                rows: Some(34),
                cell_w_px: Some(8),
                cell_h_px: Some(16),
                reason: Some(ResizeReason::DesktopTabSwitch),
            },
        )
        .await
        .unwrap();

        // Clear screen, print 2 lines + partial prompt, then compact into screen.ckpt.zlib.
        mgr1.inject_tab_output(
            &dev_tab_id,
            b"\x1b[2J\x1b[1;1HPRIMARY_ROW_0\r\nPRIMARY_ROW_1\r\nPROMPT_CKPT> ".to_vec(),
        );
        assert!(
            mgr1.compact_tab_now(&dev_tab_id, false).await,
            "primary-screen checkpoint compaction must succeed"
        );

        let ckpt_path = opts.history_dir.join(&dev_tab_id).join("screen.ckpt.zlib");
        let (hdr, _) = read_checkpoint_file(&ckpt_path).expect("read checkpoint");
        ckpt_seq = hdr.last_seq;
        assert_eq!((hdr.cols, hdr.rows), (110, 34));
        assert!(ckpt_seq > 0);

        // Append post-checkpoint primary output leaving primary cursor at (cx = 14, cy = 3),
        // then enter alt-screen (?1049h) with TUI modes + DECSTBM + ghost Bell / OSC 52 / OSC 9!
        mgr1.inject_tab_output(
            &dev_tab_id,
            b"\r\nAFTER_CKPT_ONCE\r\nPROMPT_AFTER> ".to_vec(),
        );
        let dev_sess1 = mgr1.tab_session(&dev_tab_id).unwrap();
        assert_eq!(
            dev_sess1.cursor_position(),
            (14, 4),
            "primary screen cursor before entering alt-screen"
        );
        mgr1.inject_tab_output(
            &dev_tab_id,
            b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?1004h\x1b[2;10r\x1b[1;1HALT_SCREEN_TUI_NOISE\x07\x1b]52;c;R0hPU1RfQ0xJUA==\x07\x1b]9;GHOST_NOTIF\x07".to_vec(),
        );

        mgr1.flush_history().await;
        mgr1.terminate_without_compaction();

        // Prepend a stale duplicate WAL frame with seq <= ckpt_seq to verify dedup on restore.
        let wal_path = opts.history_dir.join(&dev_tab_id).join("screen.wal");
        let existing_wal = std::fs::read(&wal_path).expect("read existing screen.wal");
        let mut combined =
            encode_pty_output_wal_frame(ckpt_seq, b"DUPLICATE_STALE_WAL_MUST_SKIP\r\n").unwrap();
        combined.extend_from_slice(&existing_wal);
        std::fs::write(&wal_path, &combined).unwrap();
    }

    // --- Server instance #2: cold-start crash recovery ---
    let mgr2 = ServerManager::new(opts.clone()).expect("start server #2");
    let (wss, tabs, _) = mgr2.workspaces_snapshot();
    assert_eq!(
        wss.len(),
        3,
        "all 3 workspaces (unnamed + Dev + EmptyBox) must restore"
    );
    assert_eq!(
        mgr2.active_workspace_id().as_deref(),
        Some(dev_ws_id.as_str()),
        "active_workspace_id must persist across restart"
    );
    let empty_ws = wss
        .iter()
        .find(|w| w.name.as_deref() == Some("EmptyBox"))
        .expect("EmptyBox restored");
    assert!(empty_ws.tab_ids.is_empty());

    let dev_meta = tabs
        .iter()
        .find(|t| t.id == dev_tab_id)
        .expect("Dev tab restored");
    assert_eq!((dev_meta.cols, dev_meta.rows), (110, 34));
    assert_eq!(dev_meta.cwd.as_deref(), Some(saved_cwd_str.as_str()));
    assert!(
        !dev_meta.attention,
        "silent replay must NOT fire ghost Bell/OSC 9 attention"
    );

    let dev_sess2 = mgr2.tab_session(&dev_tab_id).unwrap();
    assert!(dev_sess2.is_dormant() && !dev_sess2.has_live_pty());
    assert!(
        !dev_sess2.is_alt_screen(),
        "restored tab must exit alt-screen back to primary"
    );
    assert!(
        !dev_sess2.is_mouse_tracking_enabled(),
        "TUI mouse tracking modes must be reset on restore"
    );
    assert!(!dev_sess2.is_mode_enabled(1004, false));
    assert!(!dev_sess2.is_mode_enabled(2004, false));
    assert_eq!(
        dev_sess2.cursor_position(),
        (14, 4),
        "primary-screen cursor must be preserved across alt-screen exit + DECSTBM reset (not homed to 0,0)"
    );

    let screen_text = dev_sess2.viewport_plain_text().unwrap();
    assert!(
        screen_text.contains("PRIMARY_ROW_0")
            && screen_text.contains("PRIMARY_ROW_1")
            && screen_text.contains("PROMPT_CKPT>")
            && screen_text.contains("AFTER_CKPT_ONCE")
            && screen_text.contains("PROMPT_AFTER>"),
        "restored primary screen must preserve checkpoint + post-checkpoint WAL; got:\n{screen_text}"
    );
    assert!(
        !screen_text.contains("ALT_SCREEN_TUI_NOISE"),
        "alt-screen noise must not overwrite primary screen; got:\n{screen_text}"
    );
    assert!(
        !screen_text.contains("DUPLICATE_STALE_WAL_MUST_SKIP"),
        "WAL frames with seq <= ckpt.last_seq must be skipped; got:\n{screen_text}"
    );

    // Connect local client -> verify StateSnapshot.active_workspace_id & zero ghost notifications/clipboard writes.
    let (cid2, mut out2) = mgr2.register_client(true, None);
    mgr2.process_client_control(
        cid2,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let init_ctrls = extract_controls(&drain_available_frames(&mut out2));
    assert!(
        init_ctrls.iter().any(|c| matches!(
            c,
            ServerControl::StateSnapshot {
                active_workspace_id: Some(wid),
                ..
            } if wid == &dev_ws_id
        )),
        "StateSnapshot must carry persisted active_workspace_id; got {init_ctrls:?}"
    );
    assert!(
        !init_ctrls.iter().any(|c| matches!(
            c,
            ServerControl::DesktopNotification { .. }
                | ServerControl::ClipboardWrite { .. }
                | ServerControl::TabAttention {
                    attention: true,
                    ..
                }
        )),
        "silent replay must NOT emit ghost notifications or clipboard writes; got {init_ctrls:?}"
    );

    // Attach to wake Dev tab: idle prompt `PROMPT_AFTER> ` clears in-place (`\r\x1b[2K`) so row 0 is never overwritten.
    mgr2.process_client_control(
        cid2,
        ClientControl::AttachTab {
            tab_id: dev_tab_id.clone(),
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
    assert!(!dev_sess2.is_dormant() && dev_sess2.has_live_pty());
    mgr2.inject_tab_output(&dev_tab_id, b"AFTER_WAKE_ROW\r\n".to_vec());
    let after_wake_text = dev_sess2.viewport_plain_text().unwrap();
    assert!(
        after_wake_text.contains("PRIMARY_ROW_0") && after_wake_text.contains("AFTER_WAKE_ROW"),
        "waking tab must keep row 0 intact; got:\n{after_wake_text}"
    );

    // Graceful shutdown while in alt-screen must still snapshot primary screen via format_primary_screen_replay.
    mgr2.inject_tab_output(
        &dev_tab_id,
        b"\x1b[?1049h\x1b[1;1HSHUTDOWN_ALT_SCREEN_CONTENT".to_vec(),
    );
    assert!(dev_sess2.is_alt_screen());
    mgr2.shutdown();

    let mgr3 = ServerManager::new(opts).expect("start server #3");
    let dev_sess3 = mgr3.tab_session(&dev_tab_id).unwrap();
    let text3 = dev_sess3.viewport_plain_text().unwrap();
    assert!(
        text3.contains("PRIMARY_ROW_0")
            && text3.contains("AFTER_CKPT_ONCE")
            && !text3.contains("SHUTDOWN_ALT_SCREEN_CONTENT"),
        "graceful shutdown during alt-screen must persist primary screen history; got:\n{text3}"
    );
    mgr3.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_double_crash_seq_continuity_and_write_pty_responsiveness_after_wake() {
    let tmp = TempDirGuard::new("v2-double-crash");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let tab_id: String;
    let ckpt_seq_1: u64;
    let seq_after_crash1_wal: u64;

    // --- Run #1: checkpoint + WAL output -> Crash #1 ---
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("start server #1");
        let (_, tabs, _) = mgr1.workspaces_snapshot();
        tab_id = tabs[0].id.clone();
        mgr1.spawn_custom_command_in_tab(
            &tab_id,
            Some("/bin/sh".to_string()),
            vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
            None,
        )
        .expect("spawn silent sleep");
        tokio::time::sleep(Duration::from_millis(40)).await;

        mgr1.inject_tab_output(&tab_id, b"\x1b[2J\x1b[1;1HCRASH1_CKPT_LINE\r\n".to_vec());
        assert!(mgr1.compact_tab_now(&tab_id, false).await);
        let tab1 = mgr1.tab_session(&tab_id).unwrap();
        ckpt_seq_1 = tab1.current_seq();
        assert!(ckpt_seq_1 >= 1);

        mgr1.inject_tab_output(&tab_id, b"CRASH1_WAL_LINE\r\n".to_vec());
        seq_after_crash1_wal = tab1.current_seq();
        assert!(seq_after_crash1_wal > ckpt_seq_1);

        mgr1.flush_history().await;
        mgr1.terminate_without_compaction();
    }

    // --- Run #2: restore -> verify seq resumed -> wake -> verify WritePty -> new output -> Crash #2 ---
    let seq_after_crash2_wal: u64;
    {
        let mgr2 = ServerManager::new(opts.clone()).expect("start server #2");
        let tab2 = mgr2.tab_session(&tab_id).unwrap();
        assert!(tab2.is_dormant());
        assert_eq!(
            tab2.current_seq(),
            seq_after_crash1_wal,
            "restored SeqEventRing must resume from max(ckpt.last_seq, last_valid_wal_seq)"
        );

        let (cid2, mut out2) = mgr2.register_client(true, None);
        mgr2.process_client_control(
            cid2,
            ClientControl::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: ClientKind::LocalDesktop,
                vt_build_id: Some(vt_build_id().to_string()),
                supports_snapshot: true,
                dark: Some(true),
                supports_compression: false,
                initial_attach_size: None,
            },
        )
        .await
        .unwrap();
        let _ = drain_available_frames(&mut out2);

        mgr2.process_client_control(
            cid2,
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
        assert!(!tab2.is_dormant() && tab2.has_live_pty());

        // Replace woken shell with no-echo sleep so DA1 reply doesn't echo back into viewport.
        mgr2.spawn_custom_command_in_tab(
            &tab_id,
            Some("/bin/sh".to_string()),
            vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
            None,
        )
        .expect("spawn silent sleep #2");
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Verify WritePty callback was restored to `true` after silent replay!
        let mut tap = tab2.install_pty_write_tap();
        mgr2.inject_tab_output(&tab_id, b"\x1b[c".to_vec());
        let da1 = tokio::time::timeout(Duration::from_secs(1), tap.recv())
            .await
            .expect("DA1 WritePty reply must work after dormant silent replay + wake")
            .expect("tap open");
        assert!(
            da1.starts_with(b"\x1b[?"),
            "expected DA1 CSI ? response, got {:?}",
            String::from_utf8_lossy(&da1)
        );

        // Emit new output after restore -> seq MUST strictly exceed seq_after_crash1_wal & ckpt_seq_1.
        mgr2.inject_tab_output(&tab_id, b"CRASH2_NEW_OUTPUT_LINE\r\n".to_vec());
        seq_after_crash2_wal = tab2.current_seq();
        assert!(
            seq_after_crash2_wal > seq_after_crash1_wal && seq_after_crash2_wal > ckpt_seq_1,
            "new output seq ({seq_after_crash2_wal}) must strictly exceed prior seq ({seq_after_crash1_wal}) and ckpt ({ckpt_seq_1})"
        );

        mgr2.flush_history().await;
        mgr2.terminate_without_compaction();
    }

    // --- Run #3: restore after second crash -> ZERO lost output! ---
    let mgr3 = ServerManager::new(opts).expect("start server #3");
    let tab3 = mgr3.tab_session(&tab_id).unwrap();
    assert_eq!(tab3.current_seq(), seq_after_crash2_wal);
    let text3 = tab3.viewport_plain_text().unwrap();
    assert!(
        text3.contains("CRASH1_CKPT_LINE")
            && text3.contains("CRASH1_WAL_LINE")
            && text3.contains("CRASH2_NEW_OUTPUT_LINE"),
        "double-crash recovery must preserve ALL checkpoint + WAL #1 + WAL #2 output; got:\n{text3}"
    );
    mgr3.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_dormant_background_tab_stays_unspawned_until_attach_and_resizes_before_spawn() {
    let tmp = TempDirGuard::new("v2-dormant-wake");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let tab_fg_id: String;
    let tab_bg_id: String;

    {
        let mgr1 = ServerManager::new(opts.clone()).expect("start server #1");
        let (cid1, mut out1) = mgr1.register_client(true, None);
        mgr1.process_client_control(
            cid1,
            ClientControl::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: ClientKind::LocalDesktop,
                vt_build_id: Some(vt_build_id().to_string()),
                supports_snapshot: true,
                dark: Some(true),
                supports_compression: false,
                initial_attach_size: None,
            },
        )
        .await
        .unwrap();
        let (wss, tabs, _) = mgr1.workspaces_snapshot();
        let ws_id = wss[0].id.clone();
        tab_fg_id = tabs[0].id.clone();

        mgr1.process_client_control(
            cid1,
            ClientControl::CreateTab {
                workspace_id: ws_id,
                source_tab_id: None,
                cwd: None,
                cols: Some(80),
                rows: Some(25),
                cell_w_px: Some(8),
                cell_h_px: Some(16),
                custom_title: None,
                initial_command: None,
            },
        )
        .await
        .unwrap();
        let (_, tabs2, _) = mgr1.workspaces_snapshot();
        tab_bg_id = tabs2
            .iter()
            .find(|t| t.id != tab_fg_id)
            .unwrap()
            .id
            .clone();

        mgr1.spawn_custom_command_in_tab(
            &tab_bg_id,
            Some("/bin/sh".to_string()),
            vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
            None,
        )
        .expect("spawn silent sleep");
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Leave cursor at column > 0 on background tab.
        mgr1.inject_tab_output(&tab_bg_id, b"\x1b[2J\x1b[1;1HBG_SAVED_PROMPT> ".to_vec());
        let _ = drain_available_frames(&mut out1);
        mgr1.shutdown();
    }

    // Restart server: BOTH tabs start Dormant with zero spawned PTYs.
    let mgr2 = ServerManager::new(opts).expect("start server #2");
    let fg_sess = mgr2.tab_session(&tab_fg_id).unwrap();
    let bg_sess = mgr2.tab_session(&tab_bg_id).unwrap();
    assert!(fg_sess.is_dormant() && !fg_sess.has_live_pty());
    assert!(bg_sess.is_dormant() && !bg_sess.has_live_pty());

    let (cid2, mut out2) = mgr2.register_client(true, None);
    mgr2.process_client_control(
        cid2,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out2);

    // Attach ONLY to tab_fg -> tab_fg wakes, tab_bg MUST stay Dormant & unspawned!
    mgr2.process_client_control(
        cid2,
        ClientControl::AttachTab {
            tab_id: tab_fg_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: Some(100),
            rows: Some(30),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            reason: Some(ResizeReason::DesktopTabSwitch),
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out2);
    assert!(!fg_sess.is_dormant() && fg_sess.has_live_pty());
    assert!(
        bg_sess.is_dormant() && !bg_sess.has_live_pty(),
        "background tab MUST remain unspawned until AttachTab"
    );

    // Now AttachTab to tab_bg with 132x42 -> attach_client -> resize 132x42 -> wake prefix (`\r\x1b[2K`) -> spawn PTY at 132x42!
    mgr2.process_client_control(
        cid2,
        ClientControl::AttachTab {
            tab_id: tab_bg_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: Some(132),
            rows: Some(42),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            reason: Some(ResizeReason::DesktopTabSwitch),
        },
    )
    .await
    .unwrap();

    assert!(!bg_sess.is_dormant() && bg_sess.has_live_pty());
    assert_eq!((bg_sess.size().cols, bg_sess.size().rows), (132, 42));

    let frames = drain_available_frames(&mut out2);
    let idx_sync = frames
        .iter()
        .position(|f| {
            matches!(
                f,
                WireFrame::SnapshotChunk {
                    tab_id,
                    phase: SnapshotPhase::Ready,
                    ..
                } | WireFrame::FormatterSync { tab_id, .. }
                    if tab_id == &tab_bg_id
            )
        })
        .expect("expected initial sync frame for tab_bg");
    let idx_resize = frames
        .iter()
        .position(|f| {
            matches!(
                f,
                WireFrame::PtyResizeEvent {
                    tab_id,
                    cols: 132,
                    rows: 42,
                    ..
                } if tab_id == &tab_bg_id
            )
        })
        .expect("expected PtyResizeEvent 132x42");
    let idx_wake_prefix = frames
        .iter()
        .position(|f| {
            matches!(
                f,
                WireFrame::PtyOutput { tab_id, data, .. }
                    if tab_id == &tab_bg_id && data.as_ref() == b"\r\x1b[2K"
            )
        })
        .expect("expected wake in-place prompt clear PtyOutput when cursor_x > 0 on idle prompt");
    assert!(
        idx_sync < idx_resize && idx_resize < idx_wake_prefix,
        "strict wake ordering violated: sync={idx_sync}, resize={idx_resize}, wake_prefix={idx_wake_prefix}"
    );

    #[cfg(unix)]
    {
        mgr2.process_client_frame(
            cid2,
            WireFrame::PtyInput {
                tab_id: tab_bg_id.clone(),
                data: Bytes::from_static(b"stty size\n"),
            },
        )
        .await
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_size = false;
        while Instant::now() < deadline {
            if bg_sess
                .viewport_plain_text()
                .unwrap_or_default()
                .contains("42 132")
            {
                saw_size = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            saw_size,
            "woken PTY must spawn directly at settled 132x42 size; screen was:\n{}",
            bg_sess.viewport_plain_text().unwrap_or_default()
        );
    }

    mgr2.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_history_disabled_preserves_files_corrupt_state_backup_and_wal_ckpt_self_heal() {
    // 1. history.enabled = false skips screen/shell history while preserving layout & existing disk files.
    {
        let tmp = TempDirGuard::new("v2-hist-disabled");
        let opts = tmp.opts();
        std::fs::write(
            &opts.config_path,
            "shell = \"/bin/sh\"\n[history]\nenabled = true\n",
        )
        .unwrap();

        let tab_id: String;
        let ckpt_bytes_before: Vec<u8>;
        let shell_hist_path: PathBuf;
        {
            let mgr1 = ServerManager::new(opts.clone()).expect("start server #1");
            let (_, tabs, _) = mgr1.workspaces_snapshot();
            tab_id = tabs[0].id.clone();
            mgr1.inject_tab_output(&tab_id, b"\x1b[2J\x1b[1;1HSAVED_BEFORE_DISABLE\r\n".to_vec());
            let tab_dir = opts.history_dir.join(&tab_id);
            std::fs::create_dir_all(&tab_dir).unwrap();
            shell_hist_path = tab_dir.join("shell_history");
            std::fs::write(&shell_hist_path, b"echo keep-me\n").unwrap();
            mgr1.shutdown();
            ckpt_bytes_before =
                std::fs::read(tab_dir.join("screen.ckpt.zlib")).expect("checkpoint exists");
        }

        std::fs::write(
            &opts.config_path,
            "shell = \"/bin/sh\"\n[history]\nenabled = false\n",
        )
        .unwrap();
        {
            let mgr2 = ServerManager::new(opts.clone()).expect("start server #2");
            let (_, tabs, _) = mgr2.workspaces_snapshot();
            assert_eq!(tabs.len(), 1, "state.json layout must still restore");
            assert_eq!(tabs[0].id, tab_id);
            let sess2 = mgr2.tab_session(&tab_id).unwrap();
            assert!(
                !sess2
                    .viewport_plain_text()
                    .unwrap()
                    .contains("SAVED_BEFORE_DISABLE"),
                "history.enabled=false must skip replaying screen history"
            );
            assert!(
                shell_hist_path.exists(),
                "history.enabled=false must NOT delete existing shell_history"
            );

            mgr2.inject_tab_output(&tab_id, b"NOT_WRITTEN_WHILE_DISABLED\r\n".to_vec());
            mgr2.shutdown();
        }

        let ckpt_bytes_after = std::fs::read(
            opts.history_dir.join(&tab_id).join("screen.ckpt.zlib"),
        )
        .expect("existing checkpoint preserved");
        assert_eq!(
            ckpt_bytes_after, ckpt_bytes_before,
            "history.enabled=false must preserve existing checkpoint untouched"
        );
        assert!(shell_hist_path.exists());
    }

    // 2. Corrupt state.json backs up to `state.json.corrupt.<ts>`, recovers default workspace, and sweeps orphans.
    {
        let tmp = TempDirGuard::new("v2-corrupt-state");
        let opts = tmp.opts();
        std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
        std::fs::create_dir_all(&opts.history_dir).unwrap();
        let corrupt_payload = b"{not valid json!!!";
        std::fs::write(opts.history_dir.join("state.json"), corrupt_payload).unwrap();

        let orphan_dir = opts
            .history_dir
            .join("11111111-1111-4111-8111-111111111111");
        std::fs::create_dir_all(&orphan_dir).unwrap();
        std::fs::write(orphan_dir.join("screen.wal"), b"orphan").unwrap();

        let mgr = ServerManager::new(opts.clone()).expect("recover from corrupt state.json");
        let (wss, tabs, _) = mgr.workspaces_snapshot();
        assert_eq!(wss.len(), 1, "must recover 1 fresh default workspace");
        assert_eq!(tabs.len(), 1, "must recover 1 fresh default tab");

        let corrupt_backups: Vec<PathBuf> = std::fs::read_dir(&opts.history_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("state.json.corrupt."))
            })
            .collect();
        assert_eq!(
            corrupt_backups.len(),
            1,
            "corrupt state.json must be renamed to state.json.corrupt.<unix_ts>"
        );
        assert_eq!(std::fs::read(&corrupt_backups[0]).unwrap(), corrupt_payload);

        // Flush ensures background orphan sweep has completed.
        mgr.flush_history().await;
        assert!(
            !orphan_dir.exists(),
            "orphan tab directory must be swept on startup recovery"
        );
        mgr.shutdown();
    }

    // 3. Corrupt screen.ckpt.zlib + truncated trailing screen.wal self-heal cleanly.
    {
        let tmp = TempDirGuard::new("v2-corrupt-wal-ckpt");
        let opts = tmp.opts();
        std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

        let tab_id: String;
        {
            let mgr1 = ServerManager::new(opts.clone()).expect("start server #1");
            let (_, tabs, _) = mgr1.workspaces_snapshot();
            tab_id = tabs[0].id.clone();
            mgr1.inject_tab_output(&tab_id, b"\x1b[2J\x1b[1;1HVALID_WAL_SURVIVOR\r\n".to_vec());
            mgr1.flush_history().await;
            mgr1.terminate_without_compaction();
        }

        let tab_dir = opts.history_dir.join(&tab_id);
        let ckpt_path = tab_dir.join("screen.ckpt.zlib");
        let wal_path = tab_dir.join("screen.wal");
        std::fs::write(&ckpt_path, b"CORRUPT_DCKP_GARBAGE_BYTES").unwrap();
        let mut wal_bytes = std::fs::read(&wal_path).expect("wal exists");
        let good_wal_len = wal_bytes.len();
        wal_bytes.extend_from_slice(b"DWAL\x01\x01\x00\x00truncated_tail");
        std::fs::write(&wal_path, &wal_bytes).unwrap();

        let mgr2 = ServerManager::new(opts).expect("self-heal corrupt ckpt and trailing wal");
        assert!(
            !ckpt_path.exists(),
            "corrupt screen.ckpt.zlib must be removed cleanly"
        );
        let (frames, repaired_again) = read_wal_frames_and_repair(&wal_path).unwrap();
        assert!(!repaired_again, "trailing garbage must already be repaired");
        assert!(!frames.is_empty());
        assert_eq!(
            std::fs::metadata(&wal_path).unwrap().len() as usize,
            good_wal_len
        );

        let text = mgr2
            .tab_session(&tab_id)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        assert!(
            text.contains("VALID_WAL_SURVIVOR"),
            "valid WAL prefix must survive trailing corruption; got:\n{text}"
        );
        mgr2.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_delete_workspace_guard_and_last_empty_workspace_replacement() {
    let tmp = TempDirGuard::new("v2-delete-ws-guard");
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
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    let (wss, tabs, _) = mgr.workspaces_snapshot();
    assert_eq!(wss.len(), 1);
    assert_eq!(tabs.len(), 1);
    let ws1_id = wss[0].id.clone();
    let tab1_id = tabs[0].id.clone();

    // 1. Deleting a non-empty workspace MUST fail with `workspace_not_empty` without touching its tab.
    mgr.process_client_control(
        cid,
        ClientControl::DeleteWorkspace {
            workspace_id: ws1_id.clone(),
        },
    )
    .await
    .unwrap();
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::Error { code, .. } if code == "workspace_not_empty")),
        "expected workspace_not_empty error; got {ctrls:?}"
    );
    assert!(
        mgr.tab_session(&tab1_id).is_some(),
        "rejected DeleteWorkspace must NOT tear down active tab"
    );

    // 2. Close the last tab -> workspace remains alive in 0-tab empty state.
    mgr.process_client_control(cid, ClientControl::CloseTab { tab_id: tab1_id })
        .await
        .unwrap();
    let _ = drain_available_frames(&mut out);
    let (wss_empty, tabs_empty, _) = mgr.workspaces_snapshot();
    assert_eq!(wss_empty.len(), 1);
    assert!(wss_empty[0].tab_ids.is_empty());
    assert!(tabs_empty.is_empty());

    // 3. Delete the LAST empty workspace -> immediately replaced by 1 fresh 0-tab default workspace!
    mgr.process_client_control(
        cid,
        ClientControl::DeleteWorkspace {
            workspace_id: ws1_id.clone(),
        },
    )
    .await
    .unwrap();
    let del_ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        !del_ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::Error { .. })),
        "deleting empty workspace must succeed; got {del_ctrls:?}"
    );
    let snap_ws = del_ctrls
        .iter()
        .find_map(|c| match c {
            ServerControl::StateSnapshot {
                workspaces,
                active_workspace_id,
                ..
            } => Some((workspaces.clone(), active_workspace_id.clone())),
            _ => None,
        })
        .expect("must broadcast StateSnapshot with replacement empty workspace");
    assert_eq!(snap_ws.0.len(), 1);
    assert_ne!(snap_ws.0[0].id, ws1_id);
    assert!(snap_ws.0[0].tab_ids.is_empty());
    assert_eq!(snap_ws.1.as_deref(), Some(snap_ws.0[0].id.as_str()));

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_clear_history_cache_close_tab_dir_cleanup_welcome_fields_and_legacy_migration() {
    // 1. Welcome.search_url_template + effective_scrollback_max_bytes + CloseTab cleanup + ClearHistoryCache.
    {
        let tmp = TempDirGuard::new("v2-clear-welcome");
        let opts = tmp.opts();
        std::fs::write(
            &opts.config_path,
            "shell = \"/bin/sh\"\nscrollback_max_bytes = 65536\n[history]\nenabled = true\nscreen_max_lines = 5000\n[content]\nsearch_url_template = \"https://duckduckgo.com/?q={query}\"\n",
        )
        .unwrap();

        let mgr = ServerManager::new(opts.clone()).expect("create server manager");
        let (local_id, mut local_out) = mgr.register_client(true, None);
        mgr.process_client_control(
            local_id,
            ClientControl::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: ClientKind::LocalDesktop,
                vt_build_id: Some(vt_build_id().to_string()),
                supports_snapshot: true,
                dark: Some(true),
                supports_compression: false,
                initial_attach_size: None,
            },
        )
        .await
        .unwrap();
        let welcome_ctrls = extract_controls(&drain_available_frames(&mut local_out));
        let welcome = welcome_ctrls
            .iter()
            .find(|c| matches!(c, ServerControl::Welcome { .. }))
            .expect("Welcome received");
        match welcome {
            ServerControl::Welcome {
                search_url_template,
                scrollback_max_bytes,
                ..
            } => {
                assert_eq!(
                    search_url_template.as_deref(),
                    Some("https://duckduckgo.com/?q={query}")
                );
                assert_eq!(
                    *scrollback_max_bytes,
                    5000 * 1024,
                    "Welcome.scrollback_max_bytes must reflect effective_scrollback_max_bytes"
                );
            }
            _ => unreachable!(),
        }

        let (wss, tabs, _) = mgr.workspaces_snapshot();
        let ws_id = wss[0].id.clone();
        let tab1_id = tabs[0].id.clone();

        mgr.process_client_control(
            local_id,
            ClientControl::CreateTab {
                workspace_id: ws_id,
                source_tab_id: None,
                cwd: None,
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
                custom_title: None,
                initial_command: None,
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

        mgr.inject_tab_output(&tab1_id, b"TAB1_HIST\r\n".to_vec());
        mgr.inject_tab_output(&tab2_id, b"TAB2_HIST\r\n".to_vec());
        mgr.flush_history().await;

        let tab1_dir = opts.history_dir.join(&tab1_id);
        let tab2_dir = opts.history_dir.join(&tab2_id);
        assert!(tab1_dir.join("screen.wal").exists());
        assert!(tab2_dir.join("screen.wal").exists());

        // CloseTab must remove `<history_dir>/<tab2_id>/` while preserving tab1.
        mgr.process_client_control(
            local_id,
            ClientControl::CloseTab {
                tab_id: tab2_id.clone(),
            },
        )
        .await
        .unwrap();
        assert!(
            !tab2_dir.exists(),
            "CloseTab must delete <history_dir>/<tab-uuid>/"
        );
        assert!(tab1_dir.exists());

        // Write window.json + shell_history so we verify ClearHistoryCache removes tab dirs
        // while preserving state.json & window.json.
        let window_json = opts.history_dir.join("window.json");
        std::fs::write(&window_json, b"{\"x\":10,\"y\":20,\"width\":900,\"height\":600}").unwrap();
        std::fs::write(tab1_dir.join("shell_history"), b"ls -la\n").unwrap();

        // Remote client MUST be rejected with `forbidden`.
        let (remote_id, mut remote_out) = mgr.register_client(false, Some("tok-rem".to_string()));
        mgr.process_client_control(
            remote_id,
            ClientControl::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: ClientKind::Web,
                vt_build_id: Some("web".to_string()),
                supports_snapshot: false,
                dark: None,
                supports_compression: false,
                initial_attach_size: None,
            },
        )
        .await
        .unwrap();
        let _ = drain_available_frames(&mut remote_out);
        mgr.process_client_control(remote_id, ClientControl::ClearHistoryCache)
            .await
            .unwrap();
        let rem_ctrls = extract_controls(&drain_available_frames(&mut remote_out));
        assert!(
            rem_ctrls
                .iter()
                .any(|c| matches!(c, ServerControl::Error { code, .. } if code == "forbidden")),
            "remote ClearHistoryCache must be rejected with forbidden; got {rem_ctrls:?}"
        );
        assert!(tab1_dir.exists(), "remote rejection must leave cache intact");

        // Local client ClearHistoryCache drains/closes WAL handles and deletes per-tab dirs.
        mgr.process_client_control(local_id, ClientControl::ClearHistoryCache)
            .await
            .unwrap();
        assert!(
            !tab1_dir.exists(),
            "local ClearHistoryCache must remove tab screen & shell history dir"
        );
        assert!(
            opts.history_dir.join("state.json").exists(),
            "ClearHistoryCache must preserve state.json"
        );
        assert!(
            window_json.exists(),
            "ClearHistoryCache must preserve window.json"
        );

        mgr.shutdown();
    }

    // 2. One-time legacy migration from `<state_dir>/workspaces.json` -> `<history_dir>/state.json`.
    {
        let tmp = TempDirGuard::new("v2-legacy-migrate");
        let opts = tmp.opts();
        std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
        std::fs::create_dir_all(&opts.state_dir).unwrap();
        let legacy_json = serde_json::json!({
            "version": 1,
            "workspaces": [
                {
                    "id": "ws-0001-legacy",
                    "name": "LegacyWork",
                    "color": "#89b4fa",
                    "icon": "code",
                    "last_active_tab_id": "tab-0001-aabbccdd",
                    "tabs": [
                        {
                            "id": "tab-0001-aabbccdd",
                            "title": "zsh",
                            "custom_title": "Main",
                            "cwd": null
                        }
                    ]
                }
            ]
        });
        std::fs::write(
            opts.state_dir.join("workspaces.json"),
            serde_json::to_vec_pretty(&legacy_json).unwrap(),
        )
        .unwrap();

        let mgr = ServerManager::new(opts.clone()).expect("migrate legacy workspaces.json");
        assert!(
            opts.history_dir.join("state.json").exists(),
            "migration must create <history_dir>/state.json"
        );
        let (wss, tabs, _) = mgr.workspaces_snapshot();
        assert_eq!(wss.len(), 1);
        assert_eq!(wss[0].name.as_deref(), Some("LegacyWork"));
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].id, "tab-0001-aabbccdd");
        assert_eq!(tabs[0].custom_title.as_deref(), Some("Main"));
        assert!(mgr.tab_session("tab-0001-aabbccdd").unwrap().is_dormant());

        mgr.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_checkpoint_rebaseline_after_history_reenable_and_clear_history_cache() {
    // (a) Start with history.enabled = false while a stale high-seq screen.ckpt.zlib exists on disk
    //     -> flip history.enabled = true at runtime -> emit new low-seq output -> crash -> restore
    //     must see the new output (NOT masked by stale high-seq ckpt), and keep shell_history.
    {
        let tmp = TempDirGuard::new("v2-reenable-stale");
        let opts = tmp.opts();
        std::fs::write(
            &opts.config_path,
            "shell = \"/bin/sh\"\n[history]\nenabled = true\n",
        )
        .unwrap();

        // Run #1: establish state.json + tab dir + shell_history, then overwrite ckpt with high last_seq=500.
        let tab_id: String;
        let tab_dir: PathBuf;
        {
            let mgr1 = ServerManager::new(opts.clone()).expect("start server #1");
            let (_, tabs, _) = mgr1.workspaces_snapshot();
            tab_id = tabs[0].id.clone();
            mgr1.inject_tab_output(&tab_id, b"\x1b[2J\x1b[1;1HSTALE_RUN1_ONLY\r\n".to_vec());
            tab_dir = opts.history_dir.join(&tab_id);
            std::fs::create_dir_all(&tab_dir).unwrap();
            std::fs::write(tab_dir.join("shell_history"), b"echo keep-after-reenable\n").unwrap();
            mgr1.shutdown();

            let stale_hdr = dorat_core::history_format::CheckpointHeader {
                cols: 80,
                rows: 25,
                max_lines: 5000,
                last_seq: 500,
            };
            dorat_core::history_format::write_checkpoint_atomic(
                &tab_dir.join("screen.ckpt.zlib"),
                &stale_hdr,
                b"\x1b[2J\x1b[1;1HSTALE_HIGH_SEQ_500\r\n",
            )
            .expect("write stale high-seq checkpoint");
        }

        // Run #2: start with history.enabled = false (ring starts at seq=0 while disk ckpt has last_seq=500).
        std::fs::write(
            &opts.config_path,
            "shell = \"/bin/sh\"\n[history]\nenabled = false\n",
        )
        .unwrap();
        {
            let mgr2 = ServerManager::new(opts.clone()).expect("start server #2 disabled");
            let tab2 = mgr2.tab_session(&tab_id).unwrap();
            assert_eq!(tab2.current_seq(), 0);

            // Emit output while disabled (seq=1), then flip history.enabled = true at runtime.
            mgr2.inject_tab_output(&tab_id, b"\x1b[2J\x1b[1;1HLINE_WHILE_DISABLED\r\n".to_vec());
            assert_eq!(tab2.current_seq(), 1);

            std::fs::write(
                &opts.config_path,
                "shell = \"/bin/sh\"\n[history]\nenabled = true\n",
            )
            .unwrap();
            mgr2.reload_config().await;

            // Emit new output at low seq=2 (strictly <= stale 500!), flush, then crash without compaction.
            mgr2.inject_tab_output(&tab_id, b"FRESH_AFTER_REENABLE\r\n".to_vec());
            assert!(tab2.current_seq() < 500);
            mgr2.flush_history().await;
            mgr2.terminate_without_compaction();
        }

        // Run #3: restart with history.enabled = true -> must restore fresh screen, NOT stale seq=500 ckpt!
        {
            let mgr3 = ServerManager::new(opts.clone()).expect("start server #3 restore");
            let text3 = mgr3
                .tab_session(&tab_id)
                .unwrap()
                .viewport_plain_text()
                .unwrap();
            assert!(
                text3.contains("LINE_WHILE_DISABLED") && text3.contains("FRESH_AFTER_REENABLE"),
                "reenabling history must purge stale high-seq ckpt and preserve continuous screen; got:\n{text3}"
            );
            assert!(
                !text3.contains("STALE_HIGH_SEQ_500"),
                "stale pre-disable checkpoint must not resurrect after re-enable; got:\n{text3}"
            );
            assert!(
                tab_dir.join("shell_history").exists(),
                "reenabling history must preserve existing shell_history"
            );

            // Runtime toggle true -> false -> output while disabled -> true -> output -> crash
            std::fs::write(
                &opts.config_path,
                "shell = \"/bin/sh\"\n[history]\nenabled = false\n",
            )
            .unwrap();
            mgr3.reload_config().await;
            mgr3.inject_tab_output(&tab_id, b"LINE_DURING_RUNTIME_DISABLE\r\n".to_vec());

            std::fs::write(
                &opts.config_path,
                "shell = \"/bin/sh\"\n[history]\nenabled = true\n",
            )
            .unwrap();
            mgr3.reload_config().await;
            mgr3.inject_tab_output(&tab_id, b"LINE_AFTER_RUNTIME_REENABLE\r\n".to_vec());
            mgr3.flush_history().await;
            mgr3.terminate_without_compaction();
        }

        // Run #4: runtime false -> true toggle must also recover continuously after crash.
        {
            let mgr4 = ServerManager::new(opts).expect("start server #4 restore");
            let text4 = mgr4
                .tab_session(&tab_id)
                .unwrap()
                .viewport_plain_text()
                .unwrap();
            assert!(
                text4.contains("LINE_WHILE_DISABLED")
                    && text4.contains("FRESH_AFTER_REENABLE")
                    && text4.contains("LINE_DURING_RUNTIME_DISABLE")
                    && text4.contains("LINE_AFTER_RUNTIME_REENABLE"),
                "runtime disable->reenable must rebaseline checkpoint continuously; got:\n{text4}"
            );
            mgr4.shutdown();
        }
    }

    // (b) ClearHistoryCache -> emit new output -> crash -> restore sees continuous screen!
    {
        let tmp = TempDirGuard::new("v2-clear-continuity");
        let opts = tmp.opts();
        std::fs::write(
            &opts.config_path,
            "shell = \"/bin/sh\"\n[history]\nenabled = true\n",
        )
        .unwrap();

        let tab_id: String;
        {
            let mgr1 = ServerManager::new(opts.clone()).expect("start server #1");
            let (local_id, mut local_out) = mgr1.register_client(true, None);
            mgr1.process_client_control(
                local_id,
                ClientControl::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    client_kind: ClientKind::LocalDesktop,
                    vt_build_id: Some(vt_build_id().to_string()),
                    supports_snapshot: true,
                    dark: Some(true),
                    supports_compression: false,
                    initial_attach_size: None,
                },
            )
            .await
            .unwrap();
            let _ = drain_available_frames(&mut local_out);

            let (_, tabs, _) = mgr1.workspaces_snapshot();
            tab_id = tabs[0].id.clone();

            // Replace default shell with silent no-echo sleep so prompt output stays deterministic.
            mgr1.spawn_custom_command_in_tab(
                &tab_id,
                Some("/bin/sh".to_string()),
                vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
                None,
            )
            .expect("spawn silent sleep");
            tokio::time::sleep(Duration::from_millis(40)).await;

            // Populate live screen and persist initial WAL/checkpoint.
            mgr1.inject_tab_output(&tab_id, b"\x1b[2J\x1b[1;1HBEFORE_CLEAR_BASELINE\r\n".to_vec());
            mgr1.flush_history().await;
            let tab_dir = opts.history_dir.join(&tab_id);
            assert!(tab_dir.exists());

            // ClearHistoryCache removes per-tab files immediately while preserving state.json.
            mgr1.process_client_control(local_id, ClientControl::ClearHistoryCache)
                .await
                .unwrap();
            assert!(!tab_dir.exists(), "ClearHistoryCache must remove tab dir");
            assert!(opts.history_dir.join("state.json").exists());

            // Emit first post-clear output (re-establishes checkpoint baseline) + second output (WAL tail),
            // then crash without graceful shutdown compaction.
            mgr1.inject_tab_output(&tab_id, b"AFTER_CLEAR_FIRST_LINE\r\n".to_vec());
            mgr1.flush_history().await;
            assert!(
                tab_dir.join("screen.ckpt.zlib").exists(),
                "first new output after ClearHistoryCache must establish a fresh checkpoint baseline"
            );

            mgr1.inject_tab_output(&tab_id, b"AFTER_CLEAR_WAL_TAIL\r\n".to_vec());
            mgr1.flush_history().await;
            mgr1.terminate_without_compaction();
        }

        // Restart after crash -> restored screen must be continuous (baseline + first + WAL tail)!
        let mgr2 = ServerManager::new(opts).expect("start server #2 after clear+crash");
        let text2 = mgr2
            .tab_session(&tab_id)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        assert!(
            text2.contains("BEFORE_CLEAR_BASELINE")
                && text2.contains("AFTER_CLEAR_FIRST_LINE")
                && text2.contains("AFTER_CLEAR_WAL_TAIL"),
            "crash recovery after ClearHistoryCache must preserve continuous screen; got:\n{text2}"
        );
        mgr2.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_create_workspace_with_empty_icon_assigns_random_unused_preset() {
    let tmp = TempDirGuard::new("create-ws-random-icon");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    let (cid, _out) = mgr.register_client(true, None);
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();

    mgr.process_client_control(
        cid,
        ClientControl::CreateWorkspace {
            name: Some("AutoIcon".to_string()),
            color: String::new(),
            icon: String::new(),
            cwd: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();

    let (wss, _, _) = mgr.workspaces_snapshot();
    let created = wss
        .iter()
        .find(|w| w.name.as_deref() == Some("AutoIcon"))
        .expect("AutoIcon workspace created");
    assert!(
        dorat_core::icons::is_valid_workspace_icon(&created.icon),
        "expected valid preset icon, got {:?}",
        created.icon
    );
    assert_ne!(
        created.icon, "terminal",
        "server must assign an unused random icon when CreateWorkspace omits icon"
    );
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_osc_empty_title_after_coding_agent_exit_never_leaves_blank_tab_title() {
    let tmp = TempDirGuard::new("agent-exit-empty-title");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();
    if let Some(home_dir) = dorat_core::user_home_dir() {
        let home_str = home_dir.to_string_lossy().into_owned();
        let home_leaf = dorat_core::workspace::default_tab_title_for_cwd(Some(&home_str));
        assert_eq!(tabs[0].cwd.as_deref(), Some(home_str.as_str()));
        assert_eq!(tabs[0].initial_title.as_deref(), Some(home_leaf.as_str()));
        assert_eq!(tabs[0].title, home_leaf);
    }
    let expected_tab1_fallback = tabs[0]
        .initial_title
        .clone()
        .unwrap_or_else(|| "agent-proj".to_string());

    // Case 1: Tab emits OSC 7 and coding-agent OSC 0 title -> exits clearing with OSC 0;\x07.
    mgr.inject_tab_output(
        &tab_id,
        b"\x1b]7;file://localhost/tmp/agent-proj\x07\x1b]0;codex: editing\x07".to_vec(),
    );
    let (_, tabs_running, _) = mgr.workspaces_snapshot();
    assert_eq!(tabs_running[0].title, "codex: editing");

    mgr.inject_tab_output(&tab_id, b"\x1b]0;\x07".to_vec());
    let (_, tabs_after_osc_clear, _) = mgr.workspaces_snapshot();
    assert_eq!(
        tabs_after_osc_clear[0].title, expected_tab1_fallback,
        "empty OSC 0 on agent exit must restore initial_title/CWD fallback instead of blank title"
    );

    // Case 2: New tab with cwd: None falls back to home directory and gets deduplicated initial_title.
    let (cid, _out) = mgr.register_client(true, None);
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let (wss, _, _) = mgr.workspaces_snapshot();
    let ws_id = wss[0].id.clone();
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id,
            source_tab_id: None,
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (_, all_tabs, _) = mgr.workspaces_snapshot();
    let t2_init = all_tabs
        .iter()
        .find(|t| t.id != tab_id)
        .expect("second tab created");
    let tab2_id = t2_init.id.clone();
    let expected_tab2_title = if let Some(home_dir) = dorat_core::user_home_dir() {
        let home_leaf = dorat_core::workspace::default_tab_title_for_cwd(home_dir.to_str());
        let expected_dedup = format!("{home_leaf}-1");
        assert_eq!(
            t2_init.initial_title.as_deref(),
            Some(expected_dedup.as_str()),
            "tab2 must inherit home fallback and get deduplicated initial_title"
        );
        assert_eq!(t2_init.title, expected_dedup);
        expected_dedup
    } else {
        assert_eq!(t2_init.initial_title, None);
        assert_eq!(t2_init.title, "Terminal");
        "Terminal".to_string()
    };

    mgr.inject_tab_output(&tab2_id, b"\x1b]2;claude-code\x07".to_vec());
    let (_, tabs_mid, _) = mgr.workspaces_snapshot();
    let t2_mid = tabs_mid.iter().find(|t| t.id == tab2_id).unwrap();
    assert_eq!(t2_mid.title, "claude-code");

    // Agent clears title with empty OSC 2 (BEL) or whitespace OSC 0 (ST) on exit -> restores initial_title (never blank).
    mgr.inject_tab_output(&tab2_id, b"\x1b]2;\x07".to_vec());
    let (_, tabs_clear, _) = mgr.workspaces_snapshot();
    let t2_clear = tabs_clear.iter().find(|t| t.id == tab2_id).unwrap();
    assert!(!t2_clear.title.trim().is_empty());
    assert_eq!(t2_clear.title, expected_tab2_title);
    assert_eq!(t2_clear.display_title(), expected_tab2_title);

    mgr.inject_tab_output(&tab2_id, b"\x1b]0;   \x1b\\".to_vec());
    let (_, tabs_ws, _) = mgr.workspaces_snapshot();
    let t2_ws = tabs_ws.iter().find(|t| t.id == tab2_id).unwrap();
    assert_eq!(t2_ws.title, expected_tab2_title);
    assert_eq!(t2_ws.display_title(), expected_tab2_title);

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_osc7501_live_tab_emits_tab_status_and_state_snapshot() {
    let tmp = TempDirGuard::new("osc7501-tab-status");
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
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();
    assert_eq!(tabs[0].agent_status, TabAgentStatus::None);

    // 1. OSC 7501 working -> emits incremental ServerControl::TabStatus and updates StateSnapshot.
    assert!(mgr.inject_tab_output(&tab_id, b"\x1b]7501;state=working:app=codex\x07".to_vec()));
    let working_ctrl = recv_control_until(&mut out, Duration::from_secs(2), |c| {
        matches!(
            c,
            ServerControl::TabStatus {
                tab_id: tid,
                status: TabAgentStatus::Working,
                ..
            } if tid == &tab_id
        )
    })
    .await;
    assert!(
        working_ctrl.is_some(),
        "expected ServerControl::TabStatus(Working) after OSC 7501 working"
    );

    // Verify ListState StateSnapshot carries up-to-date TabMeta.agent_status.
    mgr.process_client_control(cid, ClientControl::ListState)
        .await
        .unwrap();
    let snap = recv_control_until(&mut out, Duration::from_secs(2), |c| {
        matches!(c, ServerControl::StateSnapshot { .. })
    })
    .await
    .expect("expected StateSnapshot");
    if let ServerControl::StateSnapshot { tabs, .. } = snap {
        let meta = tabs.iter().find(|t| t.id == tab_id).expect("tab in snapshot");
        assert_eq!(meta.agent_status, TabAgentStatus::Working);
    }

    // 2. Background tab `done` followed by trailing `idle` keeps unread Done latched (Review Focus #2).
    assert!(mgr.inject_tab_output(&tab_id, b"\x1b]7501;state=done\x07".to_vec()));
    let done_ctrl = recv_control_until(&mut out, Duration::from_secs(2), |c| {
        matches!(
            c,
            ServerControl::TabStatus {
                tab_id: tid,
                status: TabAgentStatus::Done,
                ..
            } if tid == &tab_id
        )
    })
    .await;
    assert!(done_ctrl.is_some(), "expected TabStatus(Done)");

    assert!(mgr.inject_tab_output(&tab_id, b"\x1b]7501;state=idle\x07".to_vec()));
    let (_, tabs_after_idle, _) = mgr.workspaces_snapshot();
    assert_eq!(
        tabs_after_idle
            .iter()
            .find(|t| t.id == tab_id)
            .unwrap()
            .agent_status,
        TabAgentStatus::Done,
        "trailing OSC 7501 idle must not erase latched background Done"
    );

    // 3. OSC 7501 clear releases osc_active and returns tab status to None.
    assert!(mgr.inject_tab_output(&tab_id, b"\x1b]7501;state=clear\x07".to_vec()));
    let clear_ctrl = recv_control_until(&mut out, Duration::from_secs(2), |c| {
        matches!(
            c,
            ServerControl::TabStatus {
                tab_id: tid,
                status: TabAgentStatus::None,
                ..
            } if tid == &tab_id
        )
    })
    .await;
    assert!(clear_ctrl.is_some(), "expected TabStatus(None) after clear");

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_abnormal_tab_exit_sets_error_status_and_restart_clears_it() {
    let tmp = TempDirGuard::new("abnormal-exit-agent-status");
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
            supports_compression: false,
            initial_attach_size: None,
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
        vec!["-c".to_string(), "exit 42".to_string()],
        None,
    )
    .expect("spawn failing command");

    let err_ctrl = recv_control_until(&mut out, Duration::from_secs(5), |c| {
        matches!(
            c,
            ServerControl::TabStatus {
                tab_id: tid,
                status: TabAgentStatus::Error,
                ..
            } if tid == &tab_id
        )
    })
    .await;
    assert!(
        err_ctrl.is_some(),
        "abnormal root PTY exit must emit ServerControl::TabStatus(Error)"
    );

    // Focus and PtyInput must NOT clear root-PTY ExitedAbnormal Error.
    mgr.process_client_control(
        cid,
        ClientControl::SetFocus {
            tab_id: Some(tab_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();
    mgr.process_client_frame(
        cid,
        WireFrame::PtyInput {
            tab_id: tab_id.clone(),
            data: Bytes::from_static(b"ls\r"),
        },
    )
    .await
    .unwrap();
    let (_, tabs_still_err, _) = mgr.workspaces_snapshot();
    assert_eq!(
        tabs_still_err
            .iter()
            .find(|t| t.id == tab_id)
            .unwrap()
            .agent_status,
        TabAgentStatus::Error
    );

    // RestartTab clears Error back to None.
    mgr.process_client_control(
        cid,
        ClientControl::RestartTab {
            tab_id: tab_id.clone(),
        },
    )
    .await
    .unwrap();
    let cleared = recv_control_until(&mut out, Duration::from_secs(5), |c| {
        matches!(
            c,
            ServerControl::TabStatus {
                tab_id: tid,
                status: TabAgentStatus::None,
                ..
            } if tid == &tab_id
        )
    })
    .await;
    assert!(
        cleared.is_some(),
        "RestartTab must clear TabAgentStatus::Error back to None"
    );

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_hello_with_initial_attach_size_auto_attaches_active_tab() {
    let tmp = TempDirGuard::new("hello-auto-attach");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");

    let (workspaces, tabs, _) = mgr.workspaces_snapshot();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(tabs.len(), 1);
    let ws_id = workspaces[0].id.clone();
    let tab1_id = tabs[0].id.clone();

    // 1. Hello WITHOUT initial_attach_size must NOT auto-attach and must return auto_attached_tab_id: None.
    let (setup_id, mut setup_out) = mgr.register_client(true, None);
    mgr.process_client_control(
        setup_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    assert!(!mgr.client_supports_compression(setup_id));
    let setup_init = drain_available_frames(&mut setup_out);
    assert!(
        extract_controls(&setup_init).iter().any(|c| matches!(
            c,
            ServerControl::Welcome {
                auto_attached_tab_id: None,
                ..
            }
        )),
        "Hello without initial_attach_size must return auto_attached_tab_id: None"
    );
    assert!(
        !setup_init.iter().any(|f| matches!(
            f,
            WireFrame::SnapshotChunk { .. } | WireFrame::FormatterSync { .. }
        )),
        "Hello without initial_attach_size must not auto-attach any tab"
    );

    // 2. Create a second tab in the active workspace and select it so last_active_tab_id == Some(tab2_id).
    mgr.process_client_control(
        setup_id,
        ClientControl::CreateTab {
            workspace_id: ws_id,
            source_tab_id: None,
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (_, tabs_after, _) = mgr.workspaces_snapshot();
    let tab2_id = tabs_after
        .iter()
        .find(|t| t.id != tab1_id)
        .expect("second tab must exist")
        .id
        .clone();
    mgr.process_client_control(
        setup_id,
        ClientControl::AttachTab {
            tab_id: tab2_id.clone(),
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
    let _ = drain_available_frames(&mut setup_out);
    assert!(mgr.inject_tab_output(&tab2_id, b"auto-attach-screen-content\r\n".to_vec()));

    // 3. RemoteDesktop Hello with initial_attach_size auto-attaches tab2 on the same RTT,
    //    records supports_compression, resizes tab2, and queues Welcome -> StateSnapshot -> Ready.
    let (remote_id, mut remote_out) = mgr.register_client(false, None);
    mgr.process_client_control(
        remote_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::RemoteDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: None,
            supports_compression: true,
            initial_attach_size: Some(TabGridSize {
                cols: 110,
                rows: 35,
                cell_w_px: 9,
                cell_h_px: 18,
            }),
        },
    )
    .await
    .unwrap();
    assert!(mgr.client_supports_compression(remote_id));

    let frames = drain_available_frames(&mut remote_out);
    let welcome_idx = frames
        .iter()
        .position(|f| {
            matches!(
                f.parse_server_control().ok().flatten(),
                Some(ServerControl::Welcome {
                    auto_attached_tab_id: Some(tid),
                    ..
                }) if tid == tab2_id
            )
        })
        .expect("expected Welcome with auto_attached_tab_id == tab2_id");
    let state_idx = frames
        .iter()
        .position(|f| {
            matches!(
                f.parse_server_control().ok().flatten(),
                Some(ServerControl::StateSnapshot { .. })
            )
        })
        .expect("expected StateSnapshot after Welcome");
    let ready_idx = frames
        .iter()
        .position(|f| {
            matches!(
                f,
                WireFrame::SnapshotChunk {
                    tab_id,
                    phase: SnapshotPhase::Ready,
                    data,
                    ..
                } if tab_id.as_str() == tab2_id && !data.is_empty()
            )
        })
        .expect("expected SnapshotChunk(Ready) for auto-attached tab");
    assert!(
        welcome_idx < state_idx && state_idx < ready_idx,
        "expected Welcome ({welcome_idx}) < StateSnapshot ({state_idx}) < SnapshotChunk(Ready) ({ready_idx})"
    );

    let tab2 = mgr.tab_session(&tab2_id).unwrap();
    assert_eq!(tab2.size().cols, 110);
    assert_eq!(tab2.size().rows, 35);

    // 4. Web Hello with initial_attach_size auto-attaches with FormatterSync and must NOT
    //    hijack the focused desktop's grid dimensions.
    mgr.process_client_control(
        remote_id,
        ClientControl::SetFocus {
            tab_id: Some(tab2_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();

    let (web_id, mut web_out) = mgr.register_client(false, Some("tok-web-auto".to_string()));
    mgr.process_client_control(
        web_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::Web,
            vt_build_id: Some("web-xterm".to_string()),
            supports_snapshot: false,
            dark: None,
            supports_compression: true,
            initial_attach_size: Some(TabGridSize {
                cols: 80,
                rows: 25,
                cell_w_px: 8,
                cell_h_px: 16,
            }),
        },
    )
    .await
    .unwrap();
    let web_frames = drain_available_frames(&mut web_out);
    let web_welcome_idx = web_frames
        .iter()
        .position(|f| {
            matches!(
                f.parse_server_control().ok().flatten(),
                Some(ServerControl::Welcome {
                    auto_attached_tab_id: Some(tid),
                    ..
                }) if tid == tab2_id
            )
        })
        .expect("Web Welcome must include auto_attached_tab_id == tab2_id");
    let web_state_idx = web_frames
        .iter()
        .position(|f| {
            matches!(
                f.parse_server_control().ok().flatten(),
                Some(ServerControl::StateSnapshot { .. })
            )
        })
        .expect("Web StateSnapshot expected");
    let web_sync_idx = web_frames
        .iter()
        .position(|f| {
            matches!(
                f,
                WireFrame::FormatterSync { tab_id, .. } if tab_id.as_str() == tab2_id
            )
        })
        .expect("Web auto-attach must emit FormatterSync");
    assert!(web_welcome_idx < web_state_idx && web_state_idx < web_sync_idx);
    assert_eq!(
        tab2.size().cols,
        110,
        "Web auto-attach must not hijack focused desktop cols"
    );
    assert_eq!(
        tab2.size().rows,
        35,
        "Web auto-attach must not hijack focused desktop rows"
    );

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_create_tab_inherits_live_cwd_and_shell_history_without_screen_history() {
    let tmp = TempDirGuard::new("inherit-cwd-hist");
    let opts = tmp.opts();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n\n[history]\nenabled = true\nshell_max_entries = 1000\n",
    )
    .unwrap();

    let dir_a_raw = tmp.path.join("dir_a");
    let dir_b_raw = tmp.path.join("dir_b_name");
    std::fs::create_dir_all(&dir_a_raw).unwrap();
    std::fs::create_dir_all(&dir_b_raw).unwrap();
    let dir_a = std::fs::canonicalize(&dir_a_raw).unwrap();
    let dir_b = std::fs::canonicalize(&dir_b_raw).unwrap();
    let dir_a_str = dir_a.to_string_lossy().into_owned();
    let dir_b_str = dir_b.to_string_lossy().into_owned();

    let mgr = ServerManager::new(opts.clone()).expect("create server manager");
    let (cid, mut out) = mgr.register_client(true, None);
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    mgr.process_client_control(
        cid,
        ClientControl::CreateWorkspace {
            name: Some("InheritWS".to_string()),
            color: "#89b4fa".to_string(),
            icon: "code".to_string(),
            cwd: Some(dir_a_str),
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();

    let (wss, _, _) = mgr.workspaces_snapshot();
    let ws = wss
        .iter()
        .find(|w| w.name.as_deref() == Some("InheritWS"))
        .expect("InheritWS created");
    let ws_id = ws.id.clone();
    let tab1_id = ws.tab_ids[0].clone();

    mgr.process_client_control(
        cid,
        ClientControl::AttachTab {
            tab_id: tab1_id.clone(),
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

    // Write marker screen output and seed Tab 1's shell_history + screen checkpoint marker.
    assert!(mgr.inject_tab_output(&tab1_id, b"SCREEN_ONLY_SECRET\r\n".to_vec()));
    let tab1_hist_dir = opts.history_dir.join(&tab1_id);
    std::fs::create_dir_all(&tab1_hist_dir).unwrap();
    std::fs::write(tab1_hist_dir.join("shell_history"), b"echo from_parent_hist\n").unwrap();
    std::fs::write(tab1_hist_dir.join("screen.ckpt.zlib"), b"parent-ckpt-marker").unwrap();

    // Live `cd` in Tab 1's shell to dir_b (without emitting OSC 7) so CreateTab must sample live OS CWD.
    mgr.process_client_frame(
        cid,
        WireFrame::PtyInput {
            tab_id: tab1_id.clone(),
            data: Bytes::from(format!("cd '{dir_b_str}'\n")),
        },
    )
    .await
    .unwrap();

    let tab1_sess = mgr.tab_session(&tab1_id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut cwd_switched = false;
    while Instant::now() < deadline {
        if tab1_sess
            .foreground_cwd()
            .and_then(|p| std::fs::canonicalize(p).ok())
            .as_ref()
            == Some(&dir_b)
        {
            cwd_switched = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        cwd_switched,
        "Tab 1 foreground_cwd should switch to dir_b; got {:?}",
        tab1_sess.foreground_cwd()
    );

    // Create Tab 2 inheriting from Tab 1.
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: Some(tab1_id.clone()),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();

    let (_, tabs_after_t2, _) = mgr.workspaces_snapshot();
    let tab2 = tabs_after_t2
        .iter()
        .find(|t| t.workspace_id == ws_id && t.id != tab1_id)
        .expect("Tab 2 created in InheritWS");
    let tab2_id = tab2.id.clone();

    assert_eq!(tab2.cwd.as_deref(), Some(dir_b_str.as_str()));
    assert_eq!(tab2.title, "dir_b_name");
    assert_eq!(tab2.initial_title.as_deref(), Some("dir_b_name"));

    let tab2_hist_dir = opts.history_dir.join(&tab2_id);
    let tab2_hist_file = tab2_hist_dir.join("shell_history");
    let copied_hist = std::fs::read_to_string(&tab2_hist_file)
        .expect("Tab 2 must inherit shell_history file");
    assert!(
        copied_hist.contains("echo from_parent_hist"),
        "expected inherited shell_history content, got {copied_hist:?}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&tab2_hist_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "inherited shell_history must have 0o600 mode");
    }
    assert!(
        !tab2_hist_dir.join("screen.ckpt.zlib").exists(),
        "Tab 2 must NOT copy Tab 1's screen.ckpt.zlib"
    );
    assert!(
        !tab2_hist_dir.join("screen.wal").exists(),
        "Tab 2 must NOT copy Tab 1's screen.wal"
    );
    let tab2_sess = mgr.tab_session(&tab2_id).unwrap();
    assert!(
        !tab2_sess
            .viewport_plain_text()
            .unwrap_or_default()
            .contains("SCREEN_ONLY_SECRET"),
        "Tab 2 screen must NOT inherit Tab 1's screen output"
    );

    // Create Tab 3 from Tab 2 -> deduplicated title "dir_b_name-1".
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: Some(tab2_id.clone()),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();

    let (_, tabs_after_t3, _) = mgr.workspaces_snapshot();
    let tab3 = tabs_after_t3
        .iter()
        .find(|t| t.workspace_id == ws_id && t.id != tab1_id && t.id != tab2_id)
        .expect("Tab 3 created in InheritWS");
    assert_eq!(tab3.cwd.as_deref(), Some(dir_b_str.as_str()));
    assert_eq!(tab3.title, "dir_b_name-1");
    assert_eq!(tab3.initial_title.as_deref(), Some("dir_b_name-1"));

    // Create Tab 4 with source_tab_id: None while client views Tab 2 in the same workspace ->
    // falls back to client's viewed_tab_id (Tab 2) and inherits dir_b + shell_history + "dir_b_name-2".
    mgr.process_client_control(
        cid,
        ClientControl::AttachTab {
            tab_id: tab2_id.clone(),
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
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: None,
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (_, tabs_after_t4, _) = mgr.workspaces_snapshot();
    let tab4 = tabs_after_t4
        .iter()
        .find(|t| {
            t.workspace_id == ws_id
                && t.id != tab1_id
                && t.id != tab2_id
                && t.id != tab3.id
        })
        .expect("Tab 4 created from viewed_tab_id");
    assert_eq!(tab4.cwd.as_deref(), Some(dir_b_str.as_str()));
    assert_eq!(tab4.title, "dir_b_name-2");
    assert_eq!(tab4.initial_title.as_deref(), Some("dir_b_name-2"));
    let tab4_hist = std::fs::read_to_string(opts.history_dir.join(&tab4.id).join("shell_history"))
        .expect("Tab 4 must inherit shell_history from viewed_tab_id");
    assert!(tab4_hist.contains("echo from_parent_hist"));

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_create_tab_empty_workspace_cross_ws_and_deleted_dir_fall_back_to_home() {
    let home_dir = dorat_core::user_home_dir().expect("home directory must exist for test");
    let home_str = home_dir.to_string_lossy().into_owned();
    let home_leaf = dorat_core::workspace::default_tab_title_for_cwd(Some(&home_str));

    let tmp = TempDirGuard::new("cross-ws-deleted-dir");
    let opts = tmp.opts();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n\n[history]\nenabled = true\nshell_max_entries = 1000\n",
    )
    .unwrap();

    let dir_a_raw = tmp.path.join("ws1_dir");
    let ephem_raw = tmp.path.join("ephemeral_gone");
    std::fs::create_dir_all(&dir_a_raw).unwrap();
    std::fs::create_dir_all(&ephem_raw).unwrap();
    let dir_a = std::fs::canonicalize(&dir_a_raw).unwrap();
    let ephem = std::fs::canonicalize(&ephem_raw).unwrap();
    let dir_a_str = dir_a.to_string_lossy().into_owned();
    let ephem_str = ephem.to_string_lossy().into_owned();

    let mgr = ServerManager::new(opts.clone()).expect("create server manager");
    let (cid, mut out) = mgr.register_client(true, None);
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    // Create Workspace 1 in dir_a and populate Tab 1's shell_history.
    mgr.process_client_control(
        cid,
        ClientControl::CreateWorkspace {
            name: Some("WS1".to_string()),
            color: "#89b4fa".to_string(),
            icon: "code".to_string(),
            cwd: Some(dir_a_str.clone()),
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (wss1, _, _) = mgr.workspaces_snapshot();
    let ws1_id = wss1
        .iter()
        .find(|w| w.name.as_deref() == Some("WS1"))
        .unwrap()
        .id
        .clone();
    let tab1_id = wss1
        .iter()
        .find(|w| w.id == ws1_id)
        .unwrap()
        .tab_ids[0]
        .clone();
    let tab1_hist_dir = opts.history_dir.join(&tab1_id);
    std::fs::create_dir_all(&tab1_hist_dir).unwrap();
    std::fs::write(tab1_hist_dir.join("shell_history"), b"echo ws1_secret_cmd\n").unwrap();

    // Create Workspace 2 and close its only tab -> 0-tab empty Workspace 2.
    mgr.process_client_control(
        cid,
        ClientControl::CreateWorkspace {
            name: Some("WS2".to_string()),
            color: "#a6e3a1".to_string(),
            icon: "terminal".to_string(),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (wss2, _, _) = mgr.workspaces_snapshot();
    let ws2_id = wss2
        .iter()
        .find(|w| w.name.as_deref() == Some("WS2"))
        .unwrap()
        .id
        .clone();
    let ws2_initial_tab = wss2
        .iter()
        .find(|w| w.id == ws2_id)
        .unwrap()
        .tab_ids[0]
        .clone();
    mgr.process_client_control(
        cid,
        ClientControl::CloseTab {
            tab_id: ws2_initial_tab,
        },
    )
    .await
    .unwrap();

    // Client views Tab 1 in WS1.
    mgr.process_client_control(
        cid,
        ClientControl::AttachTab {
            tab_id: tab1_id.clone(),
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

    // Review Focus #1: CreateTab in empty WS2 passing cross-workspace source_tab_id (tab1 in WS1)
    // must ignore tab1_id, resolve cwd to home dir, and NOT copy tab1's shell_history.
    // Also verify source_tab_id: None while client's viewed_tab_id is tab1 in WS1 ignores tab1 as well.
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws2_id.clone(),
            source_tab_id: Some(tab1_id.clone()),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (_, tabs_ws2, _) = mgr.workspaces_snapshot();
    let ws2_tab = tabs_ws2
        .iter()
        .find(|t| t.workspace_id == ws2_id)
        .expect("new tab in WS2");
    assert_eq!(ws2_tab.cwd.as_deref(), Some(home_str.as_str()));
    assert_eq!(ws2_tab.title, home_leaf);
    assert_eq!(ws2_tab.initial_title.as_deref(), Some(home_leaf.as_str()));
    assert!(
        !opts
            .history_dir
            .join(&ws2_tab.id)
            .join("shell_history")
            .exists(),
        "cross-workspace CreateTab must NOT copy Tab 1's shell_history"
    );

    // Same check with source_tab_id: None while client still views tab1 in WS1 on an empty WS3.
    mgr.process_client_control(
        cid,
        ClientControl::CreateWorkspace {
            name: Some("WS3".to_string()),
            color: "#f9e2af".to_string(),
            icon: "folder".to_string(),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (wss3, _, _) = mgr.workspaces_snapshot();
    let ws3_id = wss3
        .iter()
        .find(|w| w.name.as_deref() == Some("WS3"))
        .unwrap()
        .id
        .clone();
    let ws3_init_tab = wss3
        .iter()
        .find(|w| w.id == ws3_id)
        .unwrap()
        .tab_ids[0]
        .clone();
    mgr.process_client_control(
        cid,
        ClientControl::CloseTab {
            tab_id: ws3_init_tab,
        },
    )
    .await
    .unwrap();
    mgr.process_client_control(
        cid,
        ClientControl::AttachTab {
            tab_id: tab1_id.clone(),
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
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws3_id.clone(),
            source_tab_id: None,
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (_, tabs_ws3, _) = mgr.workspaces_snapshot();
    let ws3_tab = tabs_ws3
        .iter()
        .find(|t| t.workspace_id == ws3_id)
        .expect("new tab in empty WS3");
    assert_eq!(ws3_tab.cwd.as_deref(), Some(home_str.as_str()));
    assert_eq!(ws3_tab.title, home_leaf);
    assert!(
        !opts
            .history_dir
            .join(&ws3_tab.id)
            .join("shell_history")
            .exists(),
        "empty-workspace CreateTab(source_tab_id: None) while viewing WS1 must NOT copy Tab 1's shell_history"
    );

    // Review Focus #3: Creating a child tab from ws2_tab (whose shell_history does not exist yet) succeeds silently.
    let _ = drain_available_frames(&mut out);
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws2_id.clone(),
            source_tab_id: Some(ws2_tab.id.clone()),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let err_frames = extract_controls(&drain_available_frames(&mut out));
    assert!(
        !err_frames
            .iter()
            .any(|c| matches!(c, ServerControl::Error { .. })),
        "missing source shell_history must succeed silently without errors: {err_frames:?}"
    );
    let (_, tabs_after_no_hist, _) = mgr.workspaces_snapshot();
    let ws2_child_no_hist = tabs_after_no_hist
        .iter()
        .find(|t| t.workspace_id == ws2_id && t.id != ws2_tab.id)
        .expect("child tab from no-history source created");
    assert_eq!(ws2_child_no_hist.cwd.as_deref(), Some(home_str.as_str()));
    assert!(mgr.tab_session(&ws2_child_no_hist.id).unwrap().has_live_pty());

    // Review Focus #2: Source tab whose cwd points at a deleted directory -> child tab falls back to user_home_dir().
    mgr.inject_tab_output(
        &ws2_child_no_hist.id,
        format!("\x1b]7;file://localhost{ephem_str}\x07").into_bytes(),
    );
    std::fs::remove_dir_all(&ephem).unwrap();
    assert!(!ephem.exists());

    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws2_id.clone(),
            source_tab_id: Some(ws2_child_no_hist.id.clone()),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let err_frames2 = extract_controls(&drain_available_frames(&mut out));
    assert!(
        !err_frames2
            .iter()
            .any(|c| matches!(c, ServerControl::Error { .. })),
        "deleted source cwd must fall back to home without spawn error: {err_frames2:?}"
    );
    let (_, tabs_after_deleted, _) = mgr.workspaces_snapshot();
    let ws2_child_deleted = tabs_after_deleted
        .iter()
        .find(|t| {
            t.workspace_id == ws2_id
                && t.id != ws2_tab.id
                && t.id != ws2_child_no_hist.id
        })
        .expect("child tab from deleted-dir source created");
    assert_eq!(ws2_child_deleted.cwd.as_deref(), Some(home_str.as_str()));
    assert!(mgr.tab_session(&ws2_child_deleted.id).unwrap().has_live_pty());

    // Passing a stale client `cwd` alongside a source tab whose cwd was deleted must still
    // fall back to home dir, NOT the stale `dir_a`.
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws2_id.clone(),
            source_tab_id: Some(ws2_child_no_hist.id.clone()),
            cwd: Some(dir_a_str.clone()),
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let err_frames3 = extract_controls(&drain_available_frames(&mut out));
    assert!(
        !err_frames3
            .iter()
            .any(|c| matches!(c, ServerControl::Error { .. })),
        "deleted source cwd with stale client cwd must fall back to home without error: {err_frames3:?}"
    );
    let (_, tabs_after_stale, _) = mgr.workspaces_snapshot();
    let ws2_child_stale_cwd = tabs_after_stale
        .iter()
        .find(|t| {
            t.workspace_id == ws2_id
                && t.id != ws2_tab.id
                && t.id != ws2_child_no_hist.id
                && t.id != ws2_child_deleted.id
        })
        .expect("child tab from deleted-dir source with stale cwd created");
    assert_eq!(ws2_child_stale_cwd.cwd.as_deref(), Some(home_str.as_str()));
    assert_ne!(ws2_child_stale_cwd.cwd.as_deref(), Some(dir_a_str.as_str()));
    assert!(mgr.tab_session(&ws2_child_stale_cwd.id).unwrap().has_live_pty());

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_osc_title_protocol_codex_allowed_custom_title_locked_and_status_icon_unaffected() {
    let tmp = TempDirGuard::new("osc-protocol-codex");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let dir_a_raw = tmp.path.join("dir_a");
    std::fs::create_dir_all(&dir_a_raw).unwrap();
    let dir_a = std::fs::canonicalize(&dir_a_raw).unwrap();
    let dir_a_str = dir_a.to_string_lossy().into_owned();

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
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    mgr.process_client_control(
        cid,
        ClientControl::CreateWorkspace {
            name: Some("CodexTitleWS".to_string()),
            color: "#89b4fa".to_string(),
            icon: "code".to_string(),
            cwd: Some(dir_a_str),
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();

    let (wss, tabs, _) = mgr.workspaces_snapshot();
    let ws = wss
        .iter()
        .find(|w| w.name.as_deref() == Some("CodexTitleWS"))
        .unwrap();
    let tab_id = ws.tab_ids[0].clone();
    let tab_init = tabs.iter().find(|t| t.id == tab_id).unwrap();
    assert_eq!(tab_init.initial_title.as_deref(), Some("dir_a"));
    assert_eq!(tab_init.title, "dir_a");

    // 1. Codex OSC 7501 + OSC 0 with spinner -> status icon updates AND OSC 0 is NOT suppressed,
    //    while display_title strips the spinner so there is no duplicate icon.
    mgr.inject_tab_output(
        &tab_id,
        "\x1b]7501;state=working:app=codex\x07\x1b]0;⠋ Codex: refactoring\x07"
            .as_bytes()
            .to_vec(),
    );
    let (_, tabs_codex, _) = mgr.workspaces_snapshot();
    let tab_codex = tabs_codex.iter().find(|t| t.id == tab_id).unwrap();
    assert_eq!(tab_codex.agent_status, TabAgentStatus::Working);
    assert_eq!(tab_codex.title, "⠋ Codex: refactoring");
    assert_eq!(tab_codex.display_title(), "Codex: refactoring");

    // 2. Empty OSC 0 reverts tab.title to initial_title ("dir_a").
    mgr.inject_tab_output(&tab_id, b"\x1b]0;\x07".to_vec());
    let (_, tabs_reverted, _) = mgr.workspaces_snapshot();
    let tab_reverted = tabs_reverted.iter().find(|t| t.id == tab_id).unwrap();
    assert_eq!(tab_reverted.title, "dir_a");
    assert_eq!(tab_reverted.display_title(), "dir_a");

    // 3. RenameTab locks display_title while agent status and raw OSC title still track underneath.
    mgr.process_client_control(
        cid,
        ClientControl::RenameTab {
            tab_id: tab_id.clone(),
            custom_title: Some("My Build".to_string()),
        },
    )
    .await
    .unwrap();
    mgr.inject_tab_output(
        &tab_id,
        b"\x1b]0;vim main.rs\x07\x1b]7501;state=done\x07".to_vec(),
    );
    let (_, tabs_locked, _) = mgr.workspaces_snapshot();
    let tab_locked = tabs_locked.iter().find(|t| t.id == tab_id).unwrap();
    assert_eq!(tab_locked.display_title(), "My Build");
    assert_eq!(tab_locked.agent_status, TabAgentStatus::Done);

    // 4. Clearing custom_title unlocks and exposes "vim main.rs".
    mgr.process_client_control(
        cid,
        ClientControl::RenameTab {
            tab_id: tab_id.clone(),
            custom_title: None,
        },
    )
    .await
    .unwrap();
    let (_, tabs_unlocked, _) = mgr.workspaces_snapshot();
    let tab_unlocked = tabs_unlocked.iter().find(|t| t.id == tab_id).unwrap();
    assert_eq!(tab_unlocked.display_title(), "vim main.rs");

    // 5. Repeating an identical OSC title does not emit a redundant StateSnapshot, while
    //    changing to a distinct title does.
    let _ = drain_available_frames(&mut out);
    mgr.inject_tab_output(&tab_id, b"\x1b]0;vim main.rs\x07".to_vec());
    let dup_controls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        !dup_controls
            .iter()
            .any(|c| matches!(c, ServerControl::StateSnapshot { .. })),
        "identical OSC title must not broadcast redundant StateSnapshot: {dup_controls:?}"
    );

    mgr.inject_tab_output(&tab_id, b"\x1b]0;cargo test\x07".to_vec());
    let changed_controls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        changed_controls
            .iter()
            .any(|c| matches!(c, ServerControl::StateSnapshot { .. })),
        "changed OSC title must broadcast StateSnapshot: {changed_controls:?}"
    );

    mgr.shutdown();
}

#[test]
fn test_windows_default_shell_osc_title_detection() {
    use dorat_server::manager::is_windows_default_shell_osc_title;

    let ps = Some(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
    assert!(is_windows_default_shell_osc_title(
        r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe",
        ps
    ));
    assert!(is_windows_default_shell_osc_title(
        r"Administrator: C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe",
        ps
    ));
    assert!(is_windows_default_shell_osc_title("Windows PowerShell", ps));
    assert!(is_windows_default_shell_osc_title(
        "Administrator: Windows PowerShell",
        ps
    ));
    assert!(is_windows_default_shell_osc_title(
        "  administrator:   C:/Windows/System32/WindowsPowerShell/v1.0/powershell.exe ",
        ps
    ));
    assert!(!is_windows_default_shell_osc_title("Command Prompt", ps));
    assert!(!is_windows_default_shell_osc_title("codex", ps));
    assert!(!is_windows_default_shell_osc_title("vim", ps));
    assert!(!is_windows_default_shell_osc_title("Claude Code", ps));
    assert!(!is_windows_default_shell_osc_title("Build", ps));

    let pwsh = Some("pwsh.exe");
    assert!(is_windows_default_shell_osc_title(
        r"C:\Program Files\PowerShell\7\pwsh.exe",
        pwsh
    ));
    assert!(is_windows_default_shell_osc_title(
        r"Administrator: C:\Program Files\PowerShell\7\pwsh.exe",
        pwsh
    ));
    assert!(is_windows_default_shell_osc_title("pwsh.exe", pwsh));
    assert!(!is_windows_default_shell_osc_title("pwsh", pwsh));
    assert!(is_windows_default_shell_osc_title("Windows PowerShell", pwsh));
    assert!(is_windows_default_shell_osc_title(
        "Administrator: Windows PowerShell",
        pwsh
    ));
    assert!(!is_windows_default_shell_osc_title("codex", pwsh));

    let pwsh_bare = Some("pwsh");
    assert!(is_windows_default_shell_osc_title(
        r"C:\Program Files\PowerShell\7\pwsh.exe",
        pwsh_bare
    ));
    assert!(is_windows_default_shell_osc_title("pwsh.exe", pwsh_bare));
    assert!(is_windows_default_shell_osc_title(
        "Administrator: pwsh.exe",
        pwsh_bare
    ));
    assert!(is_windows_default_shell_osc_title(
        "Windows PowerShell",
        pwsh_bare
    ));
    assert!(!is_windows_default_shell_osc_title("codex", pwsh_bare));
    assert!(!is_windows_default_shell_osc_title("vim", pwsh_bare));
    assert!(!is_windows_default_shell_osc_title("Build", pwsh_bare));
    assert!(!is_windows_default_shell_osc_title(
        "Claude Code",
        pwsh_bare
    ));

    let ps_bare = Some("powershell");
    assert!(is_windows_default_shell_osc_title(
        r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe",
        ps_bare
    ));
    assert!(is_windows_default_shell_osc_title(
        "powershell.exe",
        ps_bare
    ));
    assert!(is_windows_default_shell_osc_title(
        "Windows PowerShell",
        ps_bare
    ));
    assert!(!is_windows_default_shell_osc_title("codex", ps_bare));
    assert!(!is_windows_default_shell_osc_title("vim", ps_bare));
    assert!(!is_windows_default_shell_osc_title("Build", ps_bare));
    assert!(!is_windows_default_shell_osc_title(
        "Claude Code",
        ps_bare
    ));

    let cmd = Some("cmd.exe");
    assert!(is_windows_default_shell_osc_title(
        r"C:\WINDOWS\system32\cmd.exe",
        cmd
    ));
    assert!(is_windows_default_shell_osc_title(
        r"Administrator: C:\WINDOWS\system32\cmd.exe",
        cmd
    ));
    assert!(is_windows_default_shell_osc_title("cmd.exe", cmd));
    assert!(!is_windows_default_shell_osc_title("cmd", cmd));
    assert!(is_windows_default_shell_osc_title("Command Prompt", cmd));
    assert!(is_windows_default_shell_osc_title(
        "Administrator: Command Prompt",
        cmd
    ));
    assert!(!is_windows_default_shell_osc_title("Windows PowerShell", cmd));
    assert!(!is_windows_default_shell_osc_title("Claude Code", cmd));

    let cmd_bare = Some("cmd");
    assert!(is_windows_default_shell_osc_title(
        r"C:\WINDOWS\system32\cmd.exe",
        cmd_bare
    ));
    assert!(is_windows_default_shell_osc_title("cmd.exe", cmd_bare));
    assert!(is_windows_default_shell_osc_title(
        "Administrator: cmd.exe",
        cmd_bare
    ));
    assert!(is_windows_default_shell_osc_title(
        "Command Prompt",
        cmd_bare
    ));
    assert!(!is_windows_default_shell_osc_title("codex", cmd_bare));
    assert!(!is_windows_default_shell_osc_title("vim", cmd_bare));
    assert!(!is_windows_default_shell_osc_title("Build", cmd_bare));
    assert!(!is_windows_default_shell_osc_title(
        "Claude Code",
        cmd_bare
    ));

    assert!(!is_windows_default_shell_osc_title(
        r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe",
        None
    ));
    assert!(!is_windows_default_shell_osc_title("Windows PowerShell", None));
    assert!(!is_windows_default_shell_osc_title("Command Prompt", None));
    assert!(!is_windows_default_shell_osc_title("codex", None));
}

#[test]
fn test_dormant_wake_prefix_classifies_idle_prompts_vs_partial_output() {
    use dorat_server::manager::dormant_wake_prefix;

    assert_eq!(dormant_wake_prefix(0, ""), b"");
    assert_eq!(dormant_wake_prefix(4, "    "), b"\r\x1b[2K");
    assert_eq!(dormant_wake_prefix(4, ""), b"\r\x1b[2K");

    for prompt in [
        "dfbb-m5-max:~ > ",
        "dfbb@mac ~ % ",
        "bash-3.2$ ",
        "root@host:/# ",
        r"PS C:\Users\alice> ",
        r"C:\Users\alice>",
        r"C:\>",
        r"D:\My Projects>",
        "<user> ~/dorat > ",
        "~/dorat ❯ ",
        "➜ ",
        "λ ",
        "» ",
        "› ",
    ] {
        assert_eq!(
            dormant_wake_prefix(prompt.chars().count() as u16, prompt),
            b"\r\x1b[2K",
            "expected idle prompt classification for {prompt:?}"
        );
    }

    for partial in [
        "PARTIAL_NO_NEWLINE",
        "dfbb-m5-max:~ > git st",
        "dfbb-m5-max:~ > git st ",
        r"C:\Users\alice> dir",
        r"C:\Users\alice>echo >",
        "Loading 100%",
        "Loading 100% ",
        "<div>",
        "<div> ",
        "</div> ",
        "<br/> ",
        "<br /> ",
        "foo>bar",
    ] {
        assert_eq!(
            dormant_wake_prefix(partial.chars().count() as u16, partial),
            b"\r\n",
            "expected partial output classification for {partial:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_dormant_wake_replaces_idle_prompt_in_place_without_phantom_enter() {
    let tmp = TempDirGuard::new("v2-dormant-wake-idle-prompt");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let tab_id: String;
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("start server #1");
        let (_, tabs, _) = mgr1.workspaces_snapshot();
        tab_id = tabs[0].id.clone();

        mgr1.spawn_custom_command_in_tab(
            &tab_id,
            Some("/bin/sh".to_string()),
            vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
            None,
        )
        .expect("park shell on tab");
        tokio::time::sleep(Duration::from_millis(40)).await;

        mgr1.inject_tab_output(
            &tab_id,
            b"\x1b[2J\x1b[1;1HPREV_OUTPUT_LINE\r\ndfbb-m5-max:~ > ".to_vec(),
        );
        let sess1 = mgr1.tab_session(&tab_id).unwrap();
        assert_eq!(sess1.cursor_position(), (16, 1));
        mgr1.shutdown();
    }

    let mgr2 = ServerManager::new(opts).expect("start server #2");
    let sess2 = mgr2.tab_session(&tab_id).unwrap();
    assert!(sess2.is_dormant() && !sess2.has_live_pty());

    let (cid2, mut out2) = mgr2.register_client(true, None);
    mgr2.process_client_control(
        cid2,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out2);

    mgr2.process_client_control(
        cid2,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            reason: Some(ResizeReason::DesktopTabSwitch),
        },
    )
    .await
    .unwrap();

    let frames = drain_available_frames(&mut out2);
    let has_in_place_clear = frames.iter().any(|f| {
        matches!(
            f,
            WireFrame::PtyOutput { tab_id: tid, data, .. }
                if tid == &tab_id && data.as_ref() == b"\r\x1b[2K"
        )
    });
    let has_crlf = frames.iter().any(|f| {
        matches!(
            f,
            WireFrame::PtyOutput { tab_id: tid, data, .. }
                if tid == &tab_id && data.as_ref() == b"\r\n"
        )
    });
    assert!(
        has_in_place_clear && !has_crlf,
        "dormant idle prompt wake must emit \\r\\x1b[2K and never \\r\\n; frames={frames:?}"
    );

    let screen = sess2.viewport_plain_text().unwrap();
    let first_line = screen.lines().next().unwrap_or("");
    assert_eq!(
        first_line, "PREV_OUTPUT_LINE",
        "PREV_OUTPUT_LINE must stay intact on row 0; got:\n{screen}"
    );
    assert!(
        !screen.contains("dfbb-m5-max:~ > "),
        "dead saved prompt must be cleared in place on row 1; got:\n{screen}"
    );
    assert_eq!(
        sess2.cursor_position().1,
        1,
        "woken shell must draw on row 1 without phantom Enter; got cursor {:?}",
        sess2.cursor_position()
    );

    mgr2.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_dormant_wake_preserves_partial_non_prompt_output_with_crlf() {
    let tmp = TempDirGuard::new("v2-dormant-wake-partial-output");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let tab_id: String;
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("start server #1");
        let (_, tabs, _) = mgr1.workspaces_snapshot();
        tab_id = tabs[0].id.clone();

        mgr1.spawn_custom_command_in_tab(
            &tab_id,
            Some("/bin/sh".to_string()),
            vec!["-c".to_string(), "stty -echo; sleep 30".to_string()],
            None,
        )
        .expect("park shell on tab");
        tokio::time::sleep(Duration::from_millis(40)).await;

        mgr1.inject_tab_output(&tab_id, b"\x1b[2J\x1b[1;1HPARTIAL_BG_OUTPUT".to_vec());
        let sess1 = mgr1.tab_session(&tab_id).unwrap();
        assert_eq!(sess1.cursor_position(), (17, 0));
        mgr1.shutdown();
    }

    let mgr2 = ServerManager::new(opts).expect("start server #2");
    let sess2 = mgr2.tab_session(&tab_id).unwrap();
    assert!(sess2.is_dormant() && !sess2.has_live_pty());

    let (cid2, mut out2) = mgr2.register_client(true, None);
    mgr2.process_client_control(
        cid2,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out2);

    mgr2.process_client_control(
        cid2,
        ClientControl::AttachTab {
            tab_id: tab_id.clone(),
            last_seq: None,
            prefer_snapshot: true,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            reason: Some(ResizeReason::DesktopTabSwitch),
        },
    )
    .await
    .unwrap();

    let frames = drain_available_frames(&mut out2);
    let has_crlf = frames.iter().any(|f| {
        matches!(
            f,
            WireFrame::PtyOutput { tab_id: tid, data, .. }
                if tid == &tab_id && data.as_ref() == b"\r\n"
        )
    });
    assert!(
        has_crlf,
        "dormant partial output wake must emit \\r\\n; frames={frames:?}"
    );

    let screen = sess2.viewport_plain_text().unwrap();
    assert!(
        screen.contains("PARTIAL_BG_OUTPUT"),
        "partial non-prompt output must remain visible on row 0; got:\n{screen}"
    );
    assert!(
        sess2.cursor_position().1 >= 1,
        "woken shell must move to row >= 1 to preserve partial output; got cursor {:?}",
        sess2.cursor_position()
    );

    mgr2.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_create_tab_inserts_immediately_after_source_tab() {
    let tmp = TempDirGuard::new("create-tab-after");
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
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    let (wss0, _, _) = mgr.workspaces_snapshot();
    let ws_id = wss0[0].id.clone();
    let tab_a = wss0[0].tab_ids[0].clone();

    // Create Tab B after Tab A -> [A, B]
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: Some(tab_a.clone()),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (wss1, _, _) = mgr.workspaces_snapshot();
    let tab_b = wss1[0]
        .tab_ids
        .iter()
        .find(|id| *id != &tab_a)
        .unwrap()
        .clone();
    assert_eq!(wss1[0].tab_ids, vec![tab_a.clone(), tab_b.clone()]);

    // Create Tab C after Tab B -> [A, B, C]
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: Some(tab_b.clone()),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (wss2, _, _) = mgr.workspaces_snapshot();
    let tab_c = wss2[0]
        .tab_ids
        .iter()
        .find(|id| *id != &tab_a && *id != &tab_b)
        .unwrap()
        .clone();
    assert_eq!(
        wss2[0].tab_ids,
        vec![tab_a.clone(), tab_b.clone(), tab_c.clone()]
    );

    // Create Tab D with source_tab_id = Some(tab_a) -> inserted immediately after A: [A, D, B, C]
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: Some(tab_a.clone()),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (wss3, _, _) = mgr.workspaces_snapshot();
    let tab_d = wss3[0]
        .tab_ids
        .iter()
        .find(|id| *id != &tab_a && *id != &tab_b && *id != &tab_c)
        .unwrap()
        .clone();
    assert_eq!(
        wss3[0].tab_ids,
        vec![tab_a.clone(), tab_d.clone(), tab_b.clone(), tab_c.clone()],
        "new tab must be inserted immediately after explicit source_tab_id"
    );

    // Attach to Tab B, then CreateTab with source_tab_id = None -> falls back to viewed_tab_id (B): [A, D, B, E, C]
    mgr.process_client_control(
        cid,
        ClientControl::AttachTab {
            tab_id: tab_b.clone(),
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
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: None,
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (wss4, _, _) = mgr.workspaces_snapshot();
    let tab_e = wss4[0]
        .tab_ids
        .iter()
        .find(|id| *id != &tab_a && *id != &tab_b && *id != &tab_c && *id != &tab_d)
        .unwrap()
        .clone();
    assert_eq!(
        wss4[0].tab_ids,
        vec![tab_a, tab_d, tab_b, tab_e, tab_c],
        "new tab with source_tab_id=None must insert immediately after client's viewed_tab_id"
    );

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_normalize_shell_osc_title_extracts_basename_and_preserves_app_titles() {
    use dorat_server::manager::normalize_shell_osc_title;

    // 1. Windows default shell executable titles reset to "" (NEVER "pwsh.exe").
    assert_eq!(
        normalize_shell_osc_title(
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            Some(r"C:\Users\alice\dorat"),
            Some("dorat"),
            Some("pwsh.exe"),
        ),
        ""
    );
    assert_eq!(
        normalize_shell_osc_title(
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            Some(r"C:\Users\alice\dorat"),
            Some("dorat"),
            Some("powershell.exe"),
        ),
        ""
    );

    // 2. Path-like titles extract basename via cwd_display_leaf.
    assert_eq!(
        normalize_shell_osc_title("/Users/dfbb/Sites/apps/dorat", None, None, None),
        "dorat"
    );
    assert_eq!(
        normalize_shell_osc_title("~/Sites/apps/dorat/", None, None, None),
        "dorat"
    );
    assert_eq!(
        normalize_shell_osc_title(
            r"C:\Users\alice\projects\dorat",
            Some(r"C:\Users\alice\projects\dorat"),
            None,
            Some("pwsh.exe"),
        ),
        "dorat"
    );
    assert_eq!(
        normalize_shell_osc_title("dfbb@mac:/Users/dfbb/Sites/apps/dorat", None, None, None),
        "dorat"
    );
    assert_eq!(
        normalize_shell_osc_title("dfbb@mac: ~/Sites/apps/dorat", None, None, None),
        "dorat"
    );
    assert_eq!(
        normalize_shell_osc_title("~", Some("/Users/dfbb"), None, None),
        "dfbb"
    );
    assert_eq!(
        normalize_shell_osc_title("~/", Some("/Users/dfbb"), None, None),
        "dfbb"
    );
    assert_eq!(
        normalize_shell_osc_title("dfbb@mac: ~", Some("/Users/dfbb"), None, None),
        "dfbb"
    );
    assert_eq!(normalize_shell_osc_title("~", None, None, None), "~");

    // 3. Preserve creation deduplication suffix (e.g. `dorat-1`) while still in creation dir.
    assert_eq!(
        normalize_shell_osc_title(
            "/Users/dfbb/Sites/apps/dorat",
            Some("/Users/dfbb/Sites/apps/dorat"),
            Some("dorat-1"),
            None,
        ),
        "dorat-1"
    );
    assert_eq!(
        normalize_shell_osc_title(
            "dfbb@mac: ~/Sites/apps/dorat",
            Some("/Users/dfbb/Sites/apps/dorat"),
            Some("dorat-1"),
            None,
        ),
        "dorat-1"
    );
    // Moving to a different directory drops the creation suffix.
    assert_eq!(
        normalize_shell_osc_title(
            "/Users/dfbb/Sites/apps/other",
            Some("/Users/dfbb/Sites/apps/other"),
            Some("dorat-1"),
            None,
        ),
        "other"
    );

    // 4. URLs, relative branch slashes, and app titles MUST remain verbatim.
    assert_eq!(
        normalize_shell_osc_title("https://github.com/org/dorat", None, None, None),
        "https://github.com/org/dorat"
    );
    assert_eq!(
        normalize_shell_osc_title("feat/ui", None, None, None),
        "feat/ui"
    );
    assert_eq!(
        normalize_shell_osc_title("Claude Code", None, None, None),
        "Claude Code"
    );
    assert_eq!(
        normalize_shell_osc_title("vim Cargo.toml", None, None, None),
        "vim Cargo.toml"
    );
    assert_eq!(
        normalize_shell_osc_title("codex", None, None, None),
        "codex"
    );
    assert_eq!(
        normalize_shell_osc_title("user@host: vim /etc/hosts", None, None, None),
        "user@host: vim /etc/hosts"
    );

    // Hyphenated directory switching to prefix parent (`dorat-client` -> `dorat`) MUST NOT stick.
    assert_eq!(
        normalize_shell_osc_title(
            "/Users/dfbb/Sites/apps/dorat",
            Some("/Users/dfbb/Sites/apps/dorat"),
            Some("dorat-client"),
            None,
        ),
        "dorat"
    );

    // 5. End-to-end wiring via ServerManager OSC 2 injection.
    let tmp = TempDirGuard::new("osc-title-basename");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("create server manager");
    let (_, tabs0, _) = mgr.workspaces_snapshot();
    let tab_id = tabs0[0].id.clone();

    mgr.inject_tab_output(&tab_id, b"\x1b]2;alice@dev: /var/tmp/my_service\x07".to_vec());
    let (_, tabs1, _) = mgr.workspaces_snapshot();
    assert_eq!(
        tabs1.iter().find(|t| t.id == tab_id).unwrap().title,
        "my_service"
    );

    mgr.inject_tab_output(&tab_id, b"\x1b]2;Claude Code\x07".to_vec());
    let (_, tabs2, _) = mgr.workspaces_snapshot();
    assert_eq!(
        tabs2.iter().find(|t| t.id == tab_id).unwrap().title,
        "Claude Code"
    );

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_shell_history_inherits_user_history_preserves_raw_bytes_and_appends_once_on_close() {
    let tmp = TempDirGuard::new("user-history-sync");
    let fake_user_hist = tmp.path.join("fake_user_zsh_history");

    // Pre-populate fake user history with Zsh extended entries including non-UTF-8 metafied bytes
    // (0x83 followed by byte ^ 0x20) to verify 100% raw-byte preservation.
    let seed_entry_1: &[u8] = b": 1700000001:0;echo \xe4\xb8\x83\x83\xa0\n";
    let seed_entry_2: &[u8] = b": 1700000002:0;git status\n";
    let mut initial_user_bytes = Vec::new();
    initial_user_bytes.extend_from_slice(seed_entry_1);
    initial_user_bytes.extend_from_slice(seed_entry_2);
    std::fs::write(&fake_user_hist, &initial_user_bytes).unwrap();

    let mut opts = tmp.opts();
    opts.user_history_sync = true;
    opts.user_history_override = Some(fake_user_hist.clone());
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n\n[history]\nenabled = true\nshell_max_entries = 1000\n",
    )
    .unwrap();

    let mgr = ServerManager::new(opts.clone()).expect("create server manager");
    let (cid, mut out) = mgr.register_client(true, None);
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    let (wss0, _, _) = mgr.workspaces_snapshot();
    let ws_id = wss0[0].id.clone();
    let tab1_id = wss0[0].tab_ids[0].clone();
    let tab1_dir = opts.history_dir.join(&tab1_id);
    let tab1_hist = tab1_dir.join("shell_history");

    // 1. Initial tab inherited raw bytes verbatim (including Zsh metafied bytes) + 0o600 + watermark.
    let tab1_raw = std::fs::read(&tab1_hist).expect("tab1 shell_history must be seeded");
    assert_eq!(tab1_raw, initial_user_bytes);
    assert!(
        tab1_dir.join(".history_watermark").is_file(),
        "seeded tab must write .history_watermark"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&tab1_hist).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let wm_mode = std::fs::metadata(tab1_dir.join(".history_watermark"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(wm_mode, 0o600);
    }

    // 2. Append a new metafied command to Tab 1 and verify double-flush idempotency.
    let new_metafied_cmd: &[u8] = b": 1700000003:0;echo \x83\x9f\xe6\x96\x87\n";
    let mut tab1_updated = tab1_raw;
    tab1_updated.extend_from_slice(new_metafied_cmd);
    std::fs::write(&tab1_hist, &tab1_updated).unwrap();

    mgr.flush_tab_shell_history_to_user(&tab1_id, None);
    mgr.flush_tab_shell_history_to_user(&tab1_id, None);

    let user_after_double_flush = std::fs::read(&fake_user_hist).unwrap();
    let mut expected_after_flush = initial_user_bytes;
    expected_after_flush.extend_from_slice(new_metafied_cmd);
    assert_eq!(
        user_after_double_flush, expected_after_flush,
        "double flush must append new raw metafied bytes exactly once"
    );

    // 3. Simulate Bash 3.2 `history -w` rolling rewrite: oldest entry evicted so file shrinks
    //    while tail anchor (`: 1700000003:0;echo ...`) remains followed by a new command.
    let post_rewrite_cmd: &[u8] = b": 1700000004:0;echo after_bash32_rewrite\n";
    let mut rewritten = Vec::new();
    rewritten.extend_from_slice(seed_entry_2);
    rewritten.extend_from_slice(new_metafied_cmd);
    rewritten.extend_from_slice(post_rewrite_cmd);
    std::fs::write(&tab1_hist, &rewritten).unwrap();

    // Create Tab 2 from Tab 1 BEFORE closing Tab 1 -> Tab 2 inherits user history + Tab 1's
    // post-watermark command (`after_bash32_rewrite`), anchored so Tab 2 won't duplicate it.
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: Some(tab1_id.clone()),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let (wss1, _, _) = mgr.workspaces_snapshot();
    let tab2_id = wss1[0]
        .tab_ids
        .iter()
        .find(|id| *id != &tab1_id)
        .unwrap()
        .clone();
    let tab2_hist = opts.history_dir.join(&tab2_id).join("shell_history");
    let tab2_raw = std::fs::read(&tab2_hist).expect("tab2 shell_history must be seeded");
    assert!(
        tab2_raw
            .windows(post_rewrite_cmd.len())
            .any(|w| w == post_rewrite_cmd),
        "Tab 2 must inherit Tab 1's unflushed post-watermark command"
    );

    // Close Tab 1 -> flushes `post_rewrite_cmd` once before removing Tab 1 dir.
    mgr.process_client_control(
        cid,
        ClientControl::CloseTab {
            tab_id: tab1_id.clone(),
        },
    )
    .await
    .unwrap();
    let user_after_tab1_close = std::fs::read(&fake_user_hist).unwrap();
    let mut expected_after_tab1_close = expected_after_flush;
    expected_after_tab1_close.extend_from_slice(post_rewrite_cmd);
    assert_eq!(
        user_after_tab1_close, expected_after_tab1_close,
        "CloseTab after Bash 3.2 history -w rewrite must append ONLY post-anchor delta once"
    );

    // Append a Tab 2-specific command and verify shutdown flushes it once without duplicating Tab 1's delta.
    let tab2_cmd: &[u8] = b": 1700000005:0;echo tab2_only_cmd\n";
    let mut tab2_updated = tab2_raw;
    tab2_updated.extend_from_slice(tab2_cmd);
    std::fs::write(&tab2_hist, &tab2_updated).unwrap();

    mgr.shutdown();

    let user_after_shutdown = std::fs::read(&fake_user_hist).unwrap();
    let mut expected_after_shutdown = expected_after_tab1_close;
    expected_after_shutdown.extend_from_slice(tab2_cmd);
    assert_eq!(
        user_after_shutdown, expected_after_shutdown,
        "shutdown must flush Tab 2's own delta once without duplicating inherited history"
    );

    // Cold-start Server #2 + shutdown again -> watermark was re-anchored post-compaction, so zero duplicates!
    let mgr2 = ServerManager::new(opts).expect("start server #2");
    mgr2.shutdown();
    let user_after_second_shutdown = std::fs::read(&fake_user_hist).unwrap();
    assert_eq!(
        user_after_second_shutdown, expected_after_shutdown,
        "second shutdown must be strictly idempotent after post-compaction watermark re-anchor"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_clear_history_cache_does_not_reappend_seeded_user_history_on_close() {
    let tmp = TempDirGuard::new("clear-cache-no-dup-user-hist");
    let fake_user_hist = tmp.path.join("fake_user_bash_history");
    let seed_bytes = b"echo seeded_1\necho seeded_2\n";
    std::fs::write(&fake_user_hist, seed_bytes).unwrap();

    let mut opts = tmp.opts();
    opts.user_history_sync = true;
    opts.user_history_override = Some(fake_user_hist.clone());
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n\n[history]\nenabled = true\nshell_max_entries = 1000\n",
    )
    .unwrap();

    let history_dir = opts.history_dir.clone();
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
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();
    let tab_dir = history_dir.join(&tab_id);
    assert!(tab_dir.join("shell_history").is_file());

    // User clicks "Clear History Cache" while the tab's shell is still alive.
    mgr.process_client_control(cid, ClientControl::ClearHistoryCache)
        .await
        .unwrap();
    assert!(
        !tab_dir.exists(),
        "ClearHistoryCache must remove on-disk tab directory"
    );

    // Simulate surviving Bash 3.2 `history -w` / Zsh SAVEHIST recreating `shell_history`
    // containing ALL previously seeded lines plus one brand-new command.
    std::fs::create_dir_all(&tab_dir).unwrap();
    let rewritten = b"echo seeded_1\necho seeded_2\necho only_new_after_clear\n";
    std::fs::write(tab_dir.join("shell_history"), rewritten).unwrap();

    // Closing the tab must append ONLY `echo only_new_after_clear\n` (zero duplicated seed lines!).
    mgr.process_client_control(
        cid,
        ClientControl::CloseTab {
            tab_id: tab_id.clone(),
        },
    )
    .await
    .unwrap();

    let final_user = std::fs::read(&fake_user_hist).unwrap();
    assert_eq!(
        final_user,
        b"echo seeded_1\necho seeded_2\necho only_new_after_clear\n",
        "ClearHistoryCache must not cause seeded history to be duplicated back into user history"
    );
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_reset_terminal_resets_stuck_modes_and_broadcasts_ris() {
    let tmp = TempDirGuard::new("reset-terminal-broadcast");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let mgr = ServerManager::new(opts).expect("create server manager");
    let (cid1, mut out1) = mgr.register_client(true, None);
    let (cid2, mut out2) = mgr.register_client(true, None);
    for cid in [cid1, cid2] {
        mgr.process_client_control(
            cid,
            ClientControl::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: ClientKind::LocalDesktop,
                vt_build_id: Some(vt_build_id().to_string()),
                supports_snapshot: true,
                dark: Some(true),
                supports_compression: false,
                initial_attach_size: None,
            },
        )
        .await
        .unwrap();
    }
    let _ = drain_available_frames(&mut out1);
    let _ = drain_available_frames(&mut out2);

    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();
    for cid in [cid1, cid2] {
        mgr.process_client_control(
            cid,
            ClientControl::AttachTab {
                tab_id: tab_id.clone(),
                last_seq: None,
                prefer_snapshot: false,
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
                reason: None,
            },
        )
        .await
        .unwrap();
    }
    let _ = drain_available_frames(&mut out1);
    let _ = drain_available_frames(&mut out2);

    // Put terminal in alt-screen with mouse tracking, KAM, Kitty keyboard, modifyOtherKeys,
    // and an incomplete CSI sequence.
    mgr.inject_tab_output(
        &tab_id,
        b"\x1b[?1049h\x1b[?1000h\x1b[2h\x1b[>1u\x1b[>4;2m\x1b[1;2".to_vec(),
    );
    let tab = mgr.tab_session(&tab_id).unwrap();
    assert!(tab.is_alt_screen());
    assert!(tab.is_mouse_tracking_enabled());
    assert!(tab.is_mode_enabled(2, true));
    assert!(!tab.is_vt_ground());
    let _ = drain_available_frames(&mut out1);
    let _ = drain_available_frames(&mut out2);

    mgr.process_client_control(
        cid1,
        ClientControl::ResetTerminal {
            tab_id: tab_id.clone(),
        },
    )
    .await
    .unwrap();

    assert!(!tab.is_alt_screen());
    assert!(!tab.is_mouse_tracking_enabled());
    assert!(!tab.is_mode_enabled(2, true));
    assert!(tab.is_vt_ground());

    for (label, out) in [("client1", &mut out1), ("client2", &mut out2)] {
        let frames = drain_available_frames(out);
        let saw_ris = frames.iter().any(|f| {
            matches!(
                f,
                WireFrame::PtyOutput { tab_id: tid, data, .. }
                    if tid == &tab_id && data.as_ref() == b"\x18\x1bc"
            )
        });
        assert!(saw_ris, "{label} must receive CAN+RIS reset broadcast");
    }

    // Unknown tab returns tab_not_found error.
    mgr.process_client_control(
        cid1,
        ClientControl::ResetTerminal {
            tab_id: "nonexistent-tab".to_string(),
        },
    )
    .await
    .unwrap();
    let ctrls = extract_controls(&drain_available_frames(&mut out1));
    assert!(ctrls.iter().any(|c| matches!(
        c,
        ServerControl::Error { code, .. } if code == "tab_not_found"
    )));
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_clear_scrollback_and_soft_reset_broadcast_and_preserve_state() {
    let tmp = TempDirGuard::new("clear-soft-reset-broadcast");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let mgr = ServerManager::new(opts).expect("create server manager");
    let (cid1, mut out1) = mgr.register_client(true, None);
    let (cid2, mut out2) = mgr.register_client(true, None);
    for cid in [cid1, cid2] {
        mgr.process_client_control(
            cid,
            ClientControl::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: ClientKind::LocalDesktop,
                vt_build_id: Some(vt_build_id().to_string()),
                supports_snapshot: true,
                dark: Some(true),
                supports_compression: false,
                initial_attach_size: None,
            },
        )
        .await
        .unwrap();
    }
    let _ = drain_available_frames(&mut out1);
    let _ = drain_available_frames(&mut out2);
    let (_, tabs, _) = mgr.workspaces_snapshot();
    let tab_id = tabs[0].id.clone();
    for cid in [cid1, cid2] {
        mgr.process_client_control(
            cid,
            ClientControl::AttachTab {
                tab_id: tab_id.clone(),
                last_seq: None,
                prefer_snapshot: false,
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
                reason: None,
            },
        )
        .await
        .unwrap();
    }
    let _ = drain_available_frames(&mut out1);
    let _ = drain_available_frames(&mut out2);

    // Seed visible screen content on primary screen, then clear scrollback.
    mgr.inject_tab_output(&tab_id, b"keep-visible-marker\r\n".to_vec());
    let _ = drain_available_frames(&mut out1);
    let _ = drain_available_frames(&mut out2);
    mgr.process_client_control(
        cid1,
        ClientControl::ClearScrollback {
            tab_id: tab_id.clone(),
        },
    )
    .await
    .unwrap();
    let tab = mgr.tab_session(&tab_id).unwrap();
    assert!(tab.viewport_plain_text().unwrap().contains("keep-visible-marker"));
    for (label, out) in [("client1", &mut out1), ("client2", &mut out2)] {
        let frames = drain_available_frames(out);
        assert!(
            frames.iter().any(|f| matches!(
                f,
                WireFrame::PtyOutput { tab_id: tid, data, .. }
                    if tid == &tab_id && data.as_ref() == b"\x1b[3J"
            )),
            "{label} must receive ED3 clear_scrollback broadcast"
        );
    }

    // Enter alt screen with mouse tracking, bracketed paste, and text; soft reset preserves them.
    mgr.inject_tab_output(
        &tab_id,
        b"\x1b[?1049h\x1b[?1000h\x1b[?2004hsoft-keep-marker".to_vec(),
    );
    assert!(tab.is_alt_screen());
    assert!(tab.is_mouse_tracking_enabled());
    assert!(tab.is_mode_enabled(2004, false));
    let _ = drain_available_frames(&mut out1);
    let _ = drain_available_frames(&mut out2);
    mgr.process_client_control(
        cid1,
        ClientControl::SoftResetTerminal {
            tab_id: tab_id.clone(),
        },
    )
    .await
    .unwrap();
    assert!(tab.is_alt_screen());
    assert!(tab.is_mouse_tracking_enabled());
    assert!(tab.is_mode_enabled(2004, false));
    assert!(tab.viewport_plain_text().unwrap().contains("soft-keep-marker"));
    for (label, out) in [("client1", &mut out1), ("client2", &mut out2)] {
        let frames = drain_available_frames(out);
        assert!(
            frames.iter().any(|f| matches!(
                f,
                WireFrame::PtyOutput { tab_id: tid, data, .. }
                    if tid == &tab_id && data.as_ref() == b"\x1b[!p"
            )),
            "{label} must receive DECSTR soft_reset_terminal broadcast"
        );
    }

    // Unknown tab returns tab_not_found error for both new controls.
    for msg in [
        ClientControl::ClearScrollback {
            tab_id: "missing-tab".to_string(),
        },
        ClientControl::SoftResetTerminal {
            tab_id: "missing-tab".to_string(),
        },
    ] {
        mgr.process_client_control(cid1, msg).await.unwrap();
        let ctrls = extract_controls(&drain_available_frames(&mut out1));
        assert!(ctrls.iter().any(|c| matches!(
            c,
            ServerControl::Error { code, .. } if code == "tab_not_found"
        )));
    }
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_wal_restore_clears_nested_kitty_keyboard_and_modify_other_keys() {
    let tmp = TempDirGuard::new("wal-restore-kitty-reset");
    let opts = tmp.opts();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n\n[history]\nenabled = true\n",
    )
    .unwrap();

    let tab_id;
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("mgr1");
        let (cid1, mut out1) = mgr1.register_client(true, None);
        mgr1.process_client_control(
            cid1,
            ClientControl::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_kind: ClientKind::LocalDesktop,
                vt_build_id: Some(vt_build_id().to_string()),
                supports_snapshot: true,
                dark: Some(true),
                supports_compression: false,
                initial_attach_size: None,
            },
        )
        .await
        .unwrap();
        let _ = drain_available_frames(&mut out1);
        tab_id = mgr1.workspaces_snapshot().1[0].id.clone();

        mgr1.inject_tab_output(
            &tab_id,
            b"\x1b[=1u\x1b[>1u\x1b[>1u\x1b[>4;2m\x1b[2h\x1b[?1049h\x1b[>1u\x1b[>1u".to_vec(),
        );
        mgr1.flush_history().await;
        mgr1.terminate_without_compaction();
    }

    let mgr2 = ServerManager::new(opts).expect("mgr2");
    let (cid2, mut out2) = mgr2.register_client(true, None);
    mgr2.process_client_control(
        cid2,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out2);
    mgr2.process_client_control(
        cid2,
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

    let tab2 = mgr2.tab_session(&tab_id).unwrap();
    assert!(!tab2.is_alt_screen());
    assert!(!tab2.is_mode_enabled(2, true));

    let frames = drain_available_frames(&mut out2);
    let ready_data = frames
        .into_iter()
        .find_map(|f| match f {
            WireFrame::SnapshotChunk {
                phase: SnapshotPhase::Ready,
                data,
                ..
            } => Some(data),
            _ => None,
        })
        .expect("expected SnapshotPhase::Ready");
    let restore =
        SnapshotRestore::from_ready_chunk(&ready_data, true, CONTINUATION_MAX_BYTES).unwrap();
    let mut term = restore.into_terminal();
    let replay = dorat_vt::format_vt_replay(&term, 100, false, false).unwrap();
    let replay_str = String::from_utf8_lossy(&replay);
    assert!(
        !replay_str.contains("\x1b[=") && !replay_str.contains("\x1b[>4;2m"),
        "primary screen must have clean Kitty/modifyOtherKeys state after WAL restore; got: {replay_str:?}"
    );

    // Re-entering alt-screen must also have a clean Kitty stack.
    term.vt_write(b"\x1b[?1049h");
    let alt_replay = dorat_vt::format_vt_replay(&term, 100, false, false).unwrap();
    let alt_replay_str = String::from_utf8_lossy(&alt_replay);
    assert!(
        !alt_replay_str.contains("\x1b[="),
        "alt screen must have clean Kitty stack after WAL restore; got: {alt_replay_str:?}"
    );
    mgr2.shutdown();
}

// =============================================================================
// Wave 2 Server Integration Tests: Tracks 1, 2, 4, and 5 (incl. Blueprint P1-1..P1-4)
// =============================================================================

fn ieee_crc32_bytes(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

async fn send_local_hello(mgr: &Arc<ServerManager>, cid: u64, out: &mut ClientOutbound) {
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(out);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_tab_with_custom_title_and_initial_command_fires_once_on_osc133_prompt() {
    let tmp = TempDirGuard::new("t1-osc133");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("mgr");
    mgr.set_initial_command_fallback_delay(Duration::from_millis(250));

    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;
    let ws_id = mgr.workspaces_snapshot().0[0].id.clone();

    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id,
            source_tab_id: None,
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: Some("  Prod API  ".to_string()),
            initial_command: Some("echo osc133-once".to_string()),
        },
    )
    .await
    .unwrap();

    // First StateSnapshot broadcast must already carry normalized custom_title (zero flicker).
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    let snap_tabs = ctrls
        .iter()
        .find_map(|c| match c {
            ServerControl::StateSnapshot { tabs, .. } => Some(tabs.clone()),
            _ => None,
        })
        .expect("expected StateSnapshot");
    let created = snap_tabs
        .iter()
        .find(|t| t.custom_title.as_deref() == Some("Prod API"))
        .expect("first snapshot must include custom_title 'Prod API'");
    let tab_id = created.id.clone();
    let tab = mgr.tab_session(&tab_id).unwrap();
    assert!(tab.was_launched_with_initial_command());

    let mut tap = tab.install_pty_write_tap();
    // Trigger OSC 133;A prompt start -> must inject command immediately and exactly once.
    mgr.inject_tab_output(&tab_id, b"\x1b]133;A\x07".to_vec());

    let first = tokio::time::timeout(Duration::from_millis(300), tap.recv())
        .await
        .expect("expected immediate OSC 133;A write")
        .expect("tap open");
    assert_eq!(first, b"echo osc133-once\r");

    // Wait beyond the 250ms fallback delay and emit another OSC 133;A: must NEVER double-fire.
    tokio::time::sleep(Duration::from_millis(320)).await;
    mgr.inject_tab_output(&tab_id, b"\x1b]133;A\x07".to_vec());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        tap.try_recv().is_err(),
        "initial_command must never double-fire on fallback timer or second prompt"
    );

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_tab_initial_command_fallback_fires_without_osc133() {
    let tmp = TempDirGuard::new("t1-fallback");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("mgr");
    mgr.set_initial_command_fallback_delay(Duration::from_millis(50));

    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;
    let ws_id = mgr.workspaces_snapshot().0[0].id.clone();

    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id,
            source_tab_id: None,
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: Some("Fallback".to_string()),
            initial_command: Some("echo fallback-ok".to_string()),
        },
    )
    .await
    .unwrap();

    let tab_id = mgr
        .workspaces_snapshot()
        .1
        .into_iter()
        .find(|t| t.custom_title.as_deref() == Some("Fallback"))
        .unwrap()
        .id;
    let tab = mgr.tab_session(&tab_id).unwrap();
    let mut tap = tab.install_pty_write_tap();

    let got = tokio::time::timeout(Duration::from_millis(400), tap.recv())
        .await
        .expect("fallback timer must inject initial_command without OSC 133;A")
        .expect("tap open");
    assert_eq!(got, b"echo fallback-ok\r");

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(tap.try_recv().is_err(), "fallback must fire only once");
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_tab_initial_command_cancelled_on_restart_and_close_and_rejects_unsafe() {
    let tmp = TempDirGuard::new("t1-cancel-reject");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("mgr");
    mgr.set_initial_command_fallback_delay(Duration::from_millis(200));

    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;
    let ws_id = mgr.workspaces_snapshot().0[0].id.clone();

    // 1. RestartTab before fallback expires -> pending command cancelled.
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: None,
            cwd: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            custom_title: Some("RestartCancel".to_string()),
            initial_command: Some("echo never-after-restart".to_string()),
        },
    )
    .await
    .unwrap();
    let restart_tid = mgr
        .workspaces_snapshot()
        .1
        .into_iter()
        .find(|t| t.custom_title.as_deref() == Some("RestartCancel"))
        .unwrap()
        .id;
    let restart_tab = mgr.tab_session(&restart_tid).unwrap();
    let mut restart_tap = restart_tab.install_pty_write_tap();
    mgr.process_client_control(
        cid,
        ClientControl::RestartTab {
            tab_id: restart_tid.clone(),
        },
    )
    .await
    .unwrap();

    // 2. CloseTab before fallback expires -> pending command cancelled.
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: None,
            cwd: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            custom_title: Some("CloseCancel".to_string()),
            initial_command: Some("echo never-after-close".to_string()),
        },
    )
    .await
    .unwrap();
    let close_tid = mgr
        .workspaces_snapshot()
        .1
        .into_iter()
        .find(|t| t.custom_title.as_deref() == Some("CloseCancel"))
        .unwrap()
        .id;
    let close_tab = mgr.tab_session(&close_tid).unwrap();
    let mut close_tap = close_tab.install_pty_write_tap();
    mgr.process_client_control(cid, ClientControl::CloseTab { tab_id: close_tid })
        .await
        .unwrap();

    // 3. Unsafe / oversized initial_command rejected (tab created without injection).
    let oversized = "a".repeat(2049);
    for (idx, bad) in [
        "echo a\nrm -rf /",
        "echo a\recho b",
        "echo a\0b",
        oversized.as_str(),
    ]
    .iter()
    .enumerate()
    {
        let title = format!("BadCmd{idx}");
        mgr.process_client_control(
            cid,
            ClientControl::CreateTab {
                workspace_id: ws_id.clone(),
                source_tab_id: None,
                cwd: None,
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
                custom_title: Some(title.clone()),
                initial_command: Some((*bad).to_string()),
            },
        )
        .await
        .unwrap();
        let tid = mgr
            .workspaces_snapshot()
            .1
            .into_iter()
            .find(|t| t.custom_title.as_deref() == Some(title.as_str()))
            .unwrap()
            .id;
        let tab = mgr.tab_session(&tid).unwrap();
        assert!(
            !tab.was_launched_with_initial_command(),
            "rejected initial_command must not arm launch"
        );
    }

    tokio::time::sleep(Duration::from_millis(260)).await;
    assert!(
        restart_tap.try_recv().is_err(),
        "RestartTab must cancel pending initial_command"
    );
    assert!(
        close_tap.try_recv().is_err(),
        "CloseTab must cancel pending initial_command"
    );
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_workspace_applies_custom_title_and_initial_command() {
    let tmp = TempDirGuard::new("t1-create-ws");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("mgr");
    mgr.set_initial_command_fallback_delay(Duration::from_millis(300));

    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;

    mgr.process_client_control(
        cid,
        ClientControl::CreateWorkspace {
            name: Some("Ops".to_string()),
            color: "#a6e3a1".to_string(),
            icon: "terminal".to_string(),
            cwd: None,
            cols: Some(90),
            rows: Some(30),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: Some("Bastion".to_string()),
            initial_command: Some("echo ws-ssh".to_string()),
        },
    )
    .await
    .unwrap();

    let ctrls = extract_controls(&drain_available_frames(&mut out));
    let created = ctrls
        .iter()
        .find_map(|c| match c {
            ServerControl::StateSnapshot { tabs, .. } => tabs
                .iter()
                .find(|t| t.custom_title.as_deref() == Some("Bastion"))
                .cloned(),
            _ => None,
        })
        .expect("CreateWorkspace first snapshot must contain custom_title 'Bastion'");
    let tab = mgr.tab_session(&created.id).unwrap();
    assert!(tab.was_launched_with_initial_command());

    let mut tap = tab.install_pty_write_tap();
    mgr.inject_tab_output(&created.id, b"\x1b]133;A\x07".to_vec());
    let written = tokio::time::timeout(Duration::from_millis(300), tap.recv())
        .await
        .expect("OSC 133;A write")
        .expect("tap open");
    assert_eq!(written, b"echo ws-ssh\r");
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_server_manager_tiered_agent_and_task_notifications_with_prompt_summary_and_slot_id() {
    let tmp = TempDirGuard::new("t2-notify-routing");
    let opts = tmp.opts();
    std::fs::write(
        &opts.config_path,
        concat!(
            "shell = \"/bin/sh\"\n",
            "language = \"en\"\n",
            "[notifications]\n",
            "agent_policy = \"blocked_only\"\n",
            "task_policy = \"blocked_only\"\n",
            "include_prompt_summary = true\n",
        ),
    )
    .unwrap();
    let mgr = ServerManager::new(opts.clone()).expect("mgr");

    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;
    let tab_id = mgr.workspaces_snapshot().1[0].id.clone();

    // 1. Seed Working state first (passes Discovery Guard), and verify active_agent_name flows.
    mgr.inject_tab_output(
        &tab_id,
        b"\x1b]7501;state=working:app=claude:id=c1\x07".to_vec(),
    );
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        ctrls.iter().any(|c| matches!(
            c,
            ServerControl::TabStatus {
                tab_id: tid,
                status: TabAgentStatus::Working,
                runtime_status,
            } if tid == &tab_id && runtime_status.active_agent_name.as_deref() == Some("Claude Code")
        )),
        "TabStatus must carry active_agent_name='Claude Code'; got {ctrls:?}"
    );
    assert!(
        !ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::DesktopNotification { .. })),
        "Working must not emit DesktopNotification"
    );

    // 2. Write approval prompt question to screen + transition to Blocked while unfocused.
    mgr.inject_tab_output(
        &tab_id,
        b"Do you want to run cargo test now?\r\n\x1b]7501;state=blocked:app=claude:id=c1\x07"
            .to_vec(),
    );
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    let expected_slot = format!("dorat-agent-{tab_id}");
    let notif = ctrls
        .iter()
        .find_map(|c| match c {
            ServerControl::DesktopNotification {
                tab_id: tid,
                title,
                body,
                slot_id,
                category,
                ..
            } if tid == &tab_id => Some((title.clone(), body.clone(), slot_id.clone(), category.clone())),
            _ => None,
        })
        .expect("Blocked transition must emit DesktopNotification");
    assert!(
        notif.0.contains("Claude Code"),
        "title must name Claude Code, got {:?}",
        notif.0
    );
    assert!(
        notif.1.contains("Do you want to run cargo test now?"),
        "body must include extracted prompt summary, got {:?}",
        notif.1
    );
    assert_eq!(notif.2.as_deref(), Some(expected_slot.as_str()));
    assert_eq!(notif.3.as_deref(), Some("agent"));
    assert!(ctrls.iter().any(|c| matches!(
        c,
        ServerControl::TabAttention { tab_id: tid, attention: true } if tid == &tab_id
    )));

    // 3. Under BlockedOnly, Done must NOT emit DesktopNotification.
    mgr.inject_tab_output(
        &tab_id,
        b"\x1b]7501;state=done:app=claude:id=c1\x07".to_vec(),
    );
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        !ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::DesktopNotification { .. })),
        "BlockedOnly must suppress Done notifications"
    );

    // 4. Hot-reload to BlockedAndDone -> next Working -> Done emits DesktopNotification.
    std::fs::write(
        &opts.config_path,
        concat!(
            "shell = \"/bin/sh\"\n",
            "language = \"en\"\n",
            "[notifications]\n",
            "agent_policy = \"blocked_and_done\"\n",
            "task_policy = \"blocked_only\"\n",
            "include_prompt_summary = true\n",
        ),
    )
    .unwrap();
    mgr.reload_config().await;
    mgr.inject_tab_output(
        &tab_id,
        b"\x1b]7501;state=working:app=claude:id=c1\x07".to_vec(),
    );
    let _ = drain_available_frames(&mut out);
    mgr.inject_tab_output(
        &tab_id,
        b"\x1b]7501;state=done:app=claude:id=c1\x07".to_vec(),
    );
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        ctrls.iter().any(|c| matches!(
            c,
            ServerControl::DesktopNotification {
                tab_id: tid,
                slot_id: Some(slot),
                category: Some(cat),
                ..
            } if tid == &tab_id && slot == &expected_slot && cat == "agent"
        )),
        "BlockedAndDone must deliver Done DesktopNotification with agent slot_id"
    );

    // 5. Focus client on tab -> clears attention and suppresses subsequent Blocked notifications.
    mgr.process_client_control(
        cid,
        ClientControl::SetFocus {
            tab_id: Some(tab_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(ctrls.iter().any(|c| matches!(
        c,
        ServerControl::TabAttention { tab_id: tid, attention: false } if tid == &tab_id
    )));

    mgr.inject_tab_output(
        &tab_id,
        b"\x1b]7501;state=working:app=claude:id=c1\x07".to_vec(),
    );
    let _ = drain_available_frames(&mut out);
    mgr.inject_tab_output(
        &tab_id,
        b"\x1b]7501;state=blocked:app=claude:id=c1\x07".to_vec(),
    );
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        !ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::DesktopNotification { .. })),
        "focused tab must suppress DesktopNotification"
    );

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_close_and_reopen_local_tab_restores_index_title_scrollback_and_unicasts() {
    let tmp = TempDirGuard::new("t4-reopen-basic");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("mgr");

    let (client_a, mut out_a) = mgr.register_client(true, None);
    let (client_b, mut out_b) = mgr.register_client(true, None);
    send_local_hello(&mgr, client_a, &mut out_a).await;
    send_local_hello(&mgr, client_b, &mut out_b).await;

    let ws_id = mgr.workspaces_snapshot().0[0].id.clone();
    let tab0_id = mgr.workspaces_snapshot().1[0].id.clone();

    // Create a second tab so tab0 is strictly at index 0.
    mgr.process_client_control(
        client_a,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: None,
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: None,
            cell_h_px: None,
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    mgr.process_client_control(
        client_a,
        ClientControl::RenameTab {
            tab_id: tab0_id.clone(),
            custom_title: Some("Build".to_string()),
        },
    )
    .await
    .unwrap();
    mgr.inject_tab_output(&tab0_id, b"REOPEN_MARKER_4422\r\n".to_vec());
    let _ = drain_available_frames(&mut out_a);
    let _ = drain_available_frames(&mut out_b);

    // Manually close tab0.
    mgr.process_client_control(client_a, ClientControl::CloseTab { tab_id: tab0_id })
        .await
        .unwrap();
    let ctrls_a = extract_controls(&drain_available_frames(&mut out_a));
    assert!(
        ctrls_a.iter().any(|c| matches!(
            c,
            ServerControl::StateSnapshot {
                closed_tab_count: 1,
                ..
            }
        )),
        "broadcast StateSnapshot must report closed_tab_count == 1"
    );

    // Verify send_state_snapshot_to (ListState) ALSO reports closed_tab_count == 1 (Blueprint P1-2).
    mgr.process_client_control(client_b, ClientControl::ListState)
        .await
        .unwrap();
    let ctrls_b = extract_controls(&drain_available_frames(&mut out_b));
    assert!(
        ctrls_b.iter().any(|c| matches!(
            c,
            ServerControl::StateSnapshot {
                closed_tab_count: 1,
                ..
            }
        )),
        "send_state_snapshot_to must report closed_tab_count == 1"
    );

    // Client A reopens the closed tab.
    mgr.process_client_control(
        client_a,
        ClientControl::ReopenClosedTab {
            workspace_id: Some(ws_id.clone()),
            cols: Some(100),
            rows: Some(30),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
        },
    )
    .await
    .unwrap();

    let ctrls_a = extract_controls(&drain_available_frames(&mut out_a));
    let reopened = ctrls_a
        .iter()
        .find_map(|c| match c {
            ServerControl::TabReopened {
                workspace_id,
                tab_id,
                closed_tab_count,
            } => Some((workspace_id.clone(), tab_id.clone(), *closed_tab_count)),
            _ => None,
        })
        .expect("requester client_a must receive unicast TabReopened");
    assert_eq!(reopened.0, ws_id);
    assert_eq!(reopened.2, 0);

    // Client B must receive StateSnapshot(closed_tab_count == 0) but NEVER TabReopened.
    let ctrls_b = extract_controls(&drain_available_frames(&mut out_b));
    assert!(
        !ctrls_b
            .iter()
            .any(|c| matches!(c, ServerControl::TabReopened { .. })),
        "TabReopened must be unicast strictly to requesting client"
    );
    assert!(ctrls_b.iter().any(|c| matches!(
        c,
        ServerControl::StateSnapshot {
            closed_tab_count: 0,
            ..
        }
    )));

    // Verify original index 0, custom_title, and restored scrollback content.
    let (workspaces, tabs, _) = mgr.workspaces_snapshot();
    assert_eq!(workspaces[0].tab_ids[0], reopened.1);
    let restored_meta = tabs.iter().find(|t| t.id == reopened.1).unwrap();
    assert_eq!(restored_meta.custom_title.as_deref(), Some("Build"));
    let restored_text = mgr
        .tab_session(&reopened.1)
        .unwrap()
        .viewport_plain_text()
        .unwrap();
    assert!(
        restored_text.contains("REOPEN_MARKER_4422"),
        "restored viewport must contain prior scrollback; got {restored_text:?}"
    );

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_reopen_excludes_initial_command_and_clear_history_cache_broadcasts_zero() {
    let tmp = TempDirGuard::new("t4-exclusions-clear");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("mgr");

    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;
    let ws_id = mgr.workspaces_snapshot().0[0].id.clone();

    // 1. Tab launched with initial_command (Track 1 SSH Quick Connect) must be excluded.
    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id.clone(),
            source_tab_id: None,
            cwd: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            custom_title: Some("SSH Host".to_string()),
            initial_command: Some("echo ssh-sim".to_string()),
        },
    )
    .await
    .unwrap();
    let ssh_tid = mgr
        .workspaces_snapshot()
        .1
        .into_iter()
        .find(|t| t.custom_title.as_deref() == Some("SSH Host"))
        .unwrap()
        .id;
    mgr.process_client_control(cid, ClientControl::CloseTab { tab_id: ssh_tid })
        .await
        .unwrap();
    assert_eq!(
        mgr.closed_tab_count(),
        0,
        "launched_with_initial_command tabs must never enter ClosedLocalTabs"
    );

    // 2. Normal local tab manually closed enters ClosedLocalTabs, then ClearHistoryCache clears it
    //    and broadcasts StateSnapshot with closed_tab_count == 0 (Blueprint P1-1).
    let local_tid = mgr.workspaces_snapshot().1[0].id.clone();
    mgr.process_client_control(cid, ClientControl::CloseTab { tab_id: local_tid })
        .await
        .unwrap();
    assert_eq!(mgr.closed_tab_count(), 1);
    let _ = drain_available_frames(&mut out);

    mgr.process_client_control(cid, ClientControl::ClearHistoryCache)
        .await
        .unwrap();
    assert_eq!(mgr.closed_tab_count(), 0);
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        ctrls.iter().any(|c| matches!(
            c,
            ServerControl::StateSnapshot {
                closed_tab_count: 0,
                ..
            }
        )),
        "ClearHistoryCache must broadcast StateSnapshot with closed_tab_count == 0"
    );

    // ReopenClosedTab when empty is a silent no-op (no Error, no TabReopened).
    mgr.process_client_control(
        cid,
        ClientControl::ReopenClosedTab {
            workspace_id: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
        },
    )
    .await
    .unwrap();
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        !ctrls.iter().any(|c| matches!(
            c,
            ServerControl::TabReopened { .. } | ServerControl::Error { .. }
        )),
        "empty ReopenClosedTab must be a quiet no-op"
    );
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_reopen_falls_back_when_workspace_and_cwd_deleted_and_concurrent_lifo() {
    let tmp = TempDirGuard::new("t4-fallback-lifo");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("mgr");

    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;
    let ws1_id = mgr.workspaces_snapshot().0[0].id.clone();

    // Create a second workspace with a temporary CWD, close its tab, delete CWD & workspace.
    let temp_cwd = tmp.path.join("ephemeral-cwd");
    std::fs::create_dir_all(&temp_cwd).unwrap();
    mgr.process_client_control(
        cid,
        ClientControl::CreateWorkspace {
            name: Some("TempWS".to_string()),
            color: "#f38ba8".to_string(),
            icon: "terminal".to_string(),
            cwd: Some(temp_cwd.to_string_lossy().into_owned()),
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
            custom_title: Some("Orphaned".to_string()),
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let ws2_id = mgr
        .workspaces_snapshot()
        .0
        .into_iter()
        .find(|w| w.name.as_deref() == Some("TempWS"))
        .unwrap()
        .id;
    let ws2_tab = mgr
        .workspaces_snapshot()
        .1
        .into_iter()
        .find(|t| t.workspace_id == ws2_id)
        .unwrap()
        .id;

    mgr.process_client_control(cid, ClientControl::CloseTab { tab_id: ws2_tab })
        .await
        .unwrap();
    std::fs::remove_dir_all(&temp_cwd).unwrap();
    mgr.process_client_control(
        cid,
        ClientControl::DeleteWorkspace {
            workspace_id: ws2_id,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    // ReopenClosedTab must succeed into ws1 with fallback CWD.
    mgr.process_client_control(
        cid,
        ClientControl::ReopenClosedTab {
            workspace_id: None,
            cols: None,
            rows: None,
            cell_w_px: None,
            cell_h_px: None,
        },
    )
    .await
    .unwrap();
    let ctrls = extract_controls(&drain_available_frames(&mut out));
    let reopened = ctrls
        .iter()
        .find_map(|c| match c {
            ServerControl::TabReopened {
                workspace_id,
                tab_id,
                ..
            } => Some((workspace_id.clone(), tab_id.clone())),
            _ => None,
        })
        .expect("reopen must succeed with fallback workspace/CWD");
    assert_eq!(reopened.0, ws1_id);
    assert_eq!(
        mgr.workspaces_snapshot()
            .1
            .iter()
            .find(|t| t.id == reopened.1)
            .unwrap()
            .custom_title
            .as_deref(),
        Some("Orphaned")
    );

    // Close two tabs (First, then Second) and run two concurrent ReopenClosedTab calls: strict LIFO.
    mgr.process_client_control(
        cid,
        ClientControl::RenameTab {
            tab_id: reopened.1.clone(),
            custom_title: Some("Second".to_string()),
        },
    )
    .await
    .unwrap();
    let first_tid = mgr
        .workspaces_snapshot()
        .1
        .into_iter()
        .find(|t| t.id != reopened.1)
        .unwrap()
        .id;
    mgr.process_client_control(
        cid,
        ClientControl::RenameTab {
            tab_id: first_tid.clone(),
            custom_title: Some("First".to_string()),
        },
    )
    .await
    .unwrap();

    mgr.process_client_control(cid, ClientControl::CloseTab { tab_id: first_tid })
        .await
        .unwrap();
    mgr.process_client_control(
        cid,
        ClientControl::CloseTab {
            tab_id: reopened.1,
        },
    )
    .await
    .unwrap();
    assert_eq!(mgr.closed_tab_count(), 2);
    let _ = drain_available_frames(&mut out);

    let (r1, r2) = tokio::join!(
        mgr.process_client_control(
            cid,
            ClientControl::ReopenClosedTab {
                workspace_id: Some(ws1_id.clone()),
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
            },
        ),
        mgr.process_client_control(
            cid,
            ClientControl::ReopenClosedTab {
                workspace_id: Some(ws1_id.clone()),
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
            },
        )
    );
    r1.unwrap();
    r2.unwrap();
    assert_eq!(mgr.closed_tab_count(), 0);

    let reopened_ids: Vec<String> = extract_controls(&drain_available_frames(&mut out))
        .into_iter()
        .filter_map(|c| match c {
            ServerControl::TabReopened { tab_id, .. } => Some(tab_id),
            _ => None,
        })
        .collect();
    assert_eq!(reopened_ids.len(), 2);
    assert_ne!(reopened_ids[0], reopened_ids[1]);
    let tabs = mgr.workspaces_snapshot().1;
    let title0 = tabs
        .iter()
        .find(|t| t.id == reopened_ids[0])
        .unwrap()
        .custom_title
        .as_deref();
    let title1 = tabs
        .iter()
        .find(|t| t.id == reopened_ids[1])
        .unwrap()
        .custom_title
        .as_deref();
    assert_eq!((title0, title1), (Some("Second"), Some("First")));

    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_scrollback_encryption_opt_in_zero_key_touch_by_default() {
    let tmp = TempDirGuard::new("t5-opt-in-default");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let tab_id;
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("mgr1");
        tab_id = mgr1.workspaces_snapshot().1[0].id.clone();
        mgr1.inject_tab_output(&tab_id, b"PLAINTEXT_DEFAULT_5501\r\n".to_vec());
        mgr1.shutdown();
    }

    assert!(
        !opts.state_dir.join(".scrollback_key").exists(),
        "default encrypt_scrollback = false must never create .scrollback_key"
    );

    let mgr2 = ServerManager::new(opts.clone()).expect("mgr2");
    assert!(
        !opts.state_dir.join(".scrollback_key").exists(),
        "cold restart with encrypt_scrollback = false must never create .scrollback_key"
    );
    let text = mgr2
        .tab_session(&tab_id)
        .unwrap()
        .viewport_plain_text()
        .unwrap();
    assert!(text.contains("PLAINTEXT_DEFAULT_5501"));
    mgr2.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_scrollback_encryption_toggle_on_and_off_across_live_and_dormant_tabs() {
    let tmp = TempDirGuard::new("t5-toggle-live-dormant");
    let opts = tmp.opts();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = false\n",
    )
    .unwrap();

    let tab_a;
    let tab_b;
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("mgr1");
        let (cid, mut out) = mgr1.register_client(true, None);
        send_local_hello(&mgr1, cid, &mut out).await;
        let ws_id = mgr1.workspaces_snapshot().0[0].id.clone();
        tab_a = mgr1.workspaces_snapshot().1[0].id.clone();
        mgr1.process_client_control(
            cid,
            ClientControl::CreateTab {
                workspace_id: ws_id,
                source_tab_id: None,
                cwd: None,
                cols: None,
                rows: None,
                cell_w_px: None,
                cell_h_px: None,
                custom_title: None,
                initial_command: None,
            },
        )
        .await
        .unwrap();
        tab_b = mgr1
            .workspaces_snapshot()
            .1
            .into_iter()
            .find(|t| t.id != tab_a)
            .unwrap()
            .id;

        mgr1.inject_tab_output(&tab_a, b"LIVE_TAB_A_SECRET_3311\r\n".to_vec());
        mgr1.inject_tab_output(&tab_b, b"DORMANT_TAB_B_SECRET_3322\r\n".to_vec());
        mgr1.shutdown();
    }

    // Seed plain shell_history in tab_b to confirm re-encryption never touches shell_history.
    let shell_hist_path = opts.history_dir.join(&tab_b).join("shell_history");
    std::fs::write(&shell_hist_path, b"echo preserve-shell-history\n").unwrap();

    // Restart: both tab_a and tab_b start Dormant. Attach ONLY tab_a so tab_b stays Dormant.
    {
        let mgr2 = ServerManager::new(opts.clone()).expect("mgr2");
        let (cid, mut out) = mgr2.register_client(true, None);
        send_local_hello(&mgr2, cid, &mut out).await;
        mgr2.process_client_control(
            cid,
            ClientControl::AttachTab {
                tab_id: tab_a.clone(),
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
        assert!(!mgr2.tab_session(&tab_a).unwrap().is_dormant());
        assert!(mgr2.tab_session(&tab_b).unwrap().is_dormant());

        // Hot-reload encrypt_scrollback = true.
        std::fs::write(
            &opts.config_path,
            "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = true\n",
        )
        .unwrap();
        mgr2.reload_config().await;

        assert!(opts.state_dir.join(".scrollback_key").exists());
        for (tid, secret) in [
            (&tab_a, b"LIVE_TAB_A_SECRET_3311".as_slice()),
            (&tab_b, b"DORMANT_TAB_B_SECRET_3322".as_slice()),
        ] {
            let ckpt_bytes = std::fs::read(opts.history_dir.join(tid).join("screen.ckpt.zlib"))
                .expect("encrypted ckpt exists");
            assert!(
                dorat_core::history_format::is_checkpoint_bytes_encrypted(&ckpt_bytes),
                "tab {tid} checkpoint must be encrypted"
            );
            assert!(
                !ckpt_bytes.windows(secret.len()).any(|w| w == secret),
                "tab {tid} ciphertext must not contain plaintext secret"
            );
        }
        assert_eq!(
            std::fs::read(&shell_hist_path).unwrap(),
            b"echo preserve-shell-history\n"
        );

        // Hot-reload back to encrypt_scrollback = false: key must NOT be deleted.
        std::fs::write(
            &opts.config_path,
            "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = false\n",
        )
        .unwrap();
        mgr2.reload_config().await;
        assert!(
            opts.state_dir.join(".scrollback_key").exists(),
            "disabling encrypt_scrollback must preserve master key so encrypted dormant tabs remain readable"
        );
        // Hydrating dormant encrypted tab_b while encrypt_scrollback == false must still decrypt cleanly!
        let text_b = mgr2
            .tab_session(&tab_b)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        assert!(text_b.contains("DORMANT_TAB_B_SECRET_3322"));
        let text_a = mgr2
            .tab_session(&tab_a)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        assert!(text_a.contains("LIVE_TAB_A_SECRET_3311"));
        mgr2.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_dormant_encrypted_tab_close_and_reopen_reencrypts_baseline_and_clear_preserves_key() {
    let tmp = TempDirGuard::new("p1-1-dormant-enc-reopen");
    let opts = tmp.opts();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = true\n",
    )
    .unwrap();

    let orig_tab_id;
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("mgr1");
        orig_tab_id = mgr1.workspaces_snapshot().1[0].id.clone();
        mgr1.inject_tab_output(&orig_tab_id, b"DORMANT_ENC_REOPEN_8811\r\n".to_vec());
        mgr1.shutdown();
    }
    let key_path = opts.state_dir.join(".scrollback_key");
    assert!(key_path.exists());
    let orig_ckpt =
        std::fs::read(opts.history_dir.join(&orig_tab_id).join("screen.ckpt.zlib")).unwrap();
    assert!(dorat_core::history_format::is_checkpoint_bytes_encrypted(
        &orig_ckpt
    ));

    // Restart: orig_tab_id is Dormant with encrypted checkpoint on disk.
    let mgr2 = ServerManager::new(opts.clone()).expect("mgr2");
    let (cid, mut out) = mgr2.register_client(true, None);
    send_local_hello(&mgr2, cid, &mut out).await;
    assert!(mgr2.tab_session(&orig_tab_id).unwrap().is_dormant());

    // Blueprint P1-1: Close encrypted Dormant tab WITHOUT waking it first!
    mgr2.process_client_control(
        cid,
        ClientControl::CloseTab {
            tab_id: orig_tab_id.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(mgr2.closed_tab_count(), 1);
    let _ = drain_available_frames(&mut out);

    // ReopenClosedTab must restore decrypted scrollback AND persist an encrypted baseline ckpt.
    mgr2.process_client_control(
        cid,
        ClientControl::ReopenClosedTab {
            workspace_id: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: None,
            cell_h_px: None,
        },
    )
    .await
    .unwrap();
    let reopened_id = extract_controls(&drain_available_frames(&mut out))
        .into_iter()
        .find_map(|c| match c {
            ServerControl::TabReopened { tab_id, .. } => Some(tab_id),
            _ => None,
        })
        .expect("expected TabReopened");

    let restored_text = mgr2
        .tab_session(&reopened_id)
        .unwrap()
        .viewport_plain_text()
        .unwrap();
    assert!(
        restored_text.contains("DORMANT_ENC_REOPEN_8811"),
        "reopened tab must restore decrypted scrollback from dormant encrypted tab; got {restored_text:?}"
    );
    let reopened_ckpt_path = opts.history_dir.join(&reopened_id).join("screen.ckpt.zlib");
    let reopened_ckpt_bytes =
        std::fs::read(&reopened_ckpt_path).expect("reopened baseline ckpt must be persisted");
    assert!(
        dorat_core::history_format::is_checkpoint_bytes_encrypted(&reopened_ckpt_bytes),
        "reopened baseline ckpt must be encrypted when encrypt_scrollback == true"
    );

    // ClearHistoryCache clears on-disk history AND closed_tabs while preserving .scrollback_key.
    mgr2.process_client_control(cid, ClientControl::ClearHistoryCache)
        .await
        .unwrap();
    assert!(!opts.history_dir.join(&reopened_id).exists());
    assert!(
        key_path.exists(),
        "ClearHistoryCache must preserve master .scrollback_key"
    );
    assert_eq!(mgr2.closed_tab_count(), 0);
    mgr2.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_scrollback_encryption_missing_key_and_tampered_tag_recover_gracefully() {
    let tmp = TempDirGuard::new("t5-missing-tampered");
    let opts = tmp.opts();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = true\n",
    )
    .unwrap();

    // Case A: true MissingKey (encrypt_scrollback = false on restart so get_or_create is NOT called,
    // keyfile deleted -> hydration hits MissingKey and removes stale encrypted checkpoint cleanly).
    let tab_id;
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("mgr1");
        tab_id = mgr1.workspaces_snapshot().1[0].id.clone();
        mgr1.inject_tab_output(&tab_id, b"WILL_LOSE_KEY_9001\r\n".to_vec());
        mgr1.shutdown();
    }
    let key_path = opts.state_dir.join(".scrollback_key");
    let ckpt_path = opts.history_dir.join(&tab_id).join("screen.ckpt.zlib");
    assert!(key_path.exists() && ckpt_path.exists());
    std::fs::remove_file(&key_path).unwrap();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = false\n",
    )
    .unwrap();

    {
        let mgr2 = ServerManager::new(opts.clone()).expect("mgr2");
        assert!(!key_path.exists());
        let text = mgr2
            .tab_session(&tab_id)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        assert!(!text.contains("WILL_LOSE_KEY_9001"));
        assert!(
            !ckpt_path.exists(),
            "undecryptable ckpt with missing key must be moved out of active path"
        );
        let missing_quarantine = opts
            .history_dir
            .join(&tab_id)
            .join("screen.ckpt.zlib.quarantine");
        assert!(
            missing_quarantine.exists(),
            "P1-2: missing-key encrypted ckpt must be quarantined instead of deleted permanently"
        );
        // Re-enable encryption, write fresh encrypted output, and shut down cleanly.
        std::fs::write(
            &opts.config_path,
            "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = true\n",
        )
        .unwrap();
        mgr2.reload_config().await;
        mgr2.inject_tab_output(&tab_id, b"RECOVERED_AFTER_MISSING_KEY\r\n".to_vec());
        mgr2.shutdown();
    }

    // Case B: tampered AEAD ciphertext/tag with recomputed CRC32 -> AEAD rejects & removes cleanly.
    assert!(ckpt_path.exists());
    let mut bytes = std::fs::read(&ckpt_path).unwrap();
    assert!(bytes.len() > 30);
    let last_idx = bytes.len() - 1;
    bytes[last_idx] ^= 0xFF;
    let mut crc_input = Vec::with_capacity(26 + (bytes.len() - 30));
    crc_input.extend_from_slice(&bytes[0..26]);
    crc_input.extend_from_slice(&bytes[30..]);
    let new_crc = ieee_crc32_bytes(&crc_input);
    bytes[26..30].copy_from_slice(&new_crc.to_le_bytes());
    std::fs::write(&ckpt_path, &bytes).unwrap();

    let mgr3 = ServerManager::new(opts.clone()).expect("mgr3");
    let text = mgr3
        .tab_session(&tab_id)
        .unwrap()
        .viewport_plain_text()
        .unwrap();
    assert!(!text.contains("RECOVERED_AFTER_MISSING_KEY"));
    assert!(
        !ckpt_path.exists(),
        "tampered encrypted ckpt failing AEAD auth must be moved out of active path"
    );
    let quarantine_path = opts
        .history_dir
        .join(&tab_id)
        .join("screen.ckpt.zlib.quarantine");
    assert!(
        quarantine_path.exists(),
        "Audit P1-01: AEAD auth failure must quarantine encrypted ckpt instead of deleting permanently"
    );
    mgr3.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_scrollback_encryption_key_unavailable_fail_closed_and_recovers() {
    use dorat_core::history_crypto::KeyStoreMode;

    let tmp = TempDirGuard::new("p1-01-02-key-unavail");
    let opts_ok = tmp.opts();
    std::fs::write(
        &opts_ok.config_path,
        "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = true\n",
    )
    .unwrap();

    // 1. Create encrypted history while key store is healthy.
    let tab_id;
    {
        let mgr1 = ServerManager::new(opts_ok.clone()).expect("mgr1");
        assert!(!mgr1.is_history_encryption_paused());
        tab_id = mgr1.workspaces_snapshot().1[0].id.clone();
        mgr1.inject_tab_output(&tab_id, b"KEEP_ENCRYPTED_SECRET_4242\r\n".to_vec());
        mgr1.shutdown();
    }
    let ckpt_path = opts_ok.history_dir.join(&tab_id).join("screen.ckpt.zlib");
    let original_ckpt = std::fs::read(&ckpt_path).expect("encrypted ckpt exists");
    assert!(dorat_core::history_format::is_checkpoint_bytes_encrypted(&original_ckpt));

    // 2. Restart with KeyStoreMode::Unavailable (simulating locked macOS Keychain):
    //    - P1-02: disk persistence must fail-closed (paused, zero plaintext fallback)
    //    - P1-01: existing encrypted checkpoint must be preserved untouched on disk!
    let mut opts_unavail = opts_ok.clone();
    opts_unavail.history_key_store = KeyStoreMode::Unavailable;
    {
        let mgr2 = ServerManager::new(opts_unavail).expect("mgr2");
        assert!(
            mgr2.is_history_encryption_paused(),
            "P1-02: encrypt_scrollback=true with unavailable keystore must pause disk history fail-closed"
        );
        // Hydrating while unavailable skips decryption without deleting or quarantining.
        let text = mgr2
            .tab_session(&tab_id)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        assert!(!text.contains("KEEP_ENCRYPTED_SECRET_4242"));
        // New output while encryption is paused must NOT overwrite disk with plaintext.
        mgr2.inject_tab_output(&tab_id, b"MUST_NOT_WRITE_PLAINTEXT_9999\r\n".to_vec());
        mgr2.shutdown();
    }
    let after_unavail_ckpt = std::fs::read(&ckpt_path).expect("original ckpt preserved");
    assert_eq!(
        after_unavail_ckpt, original_ckpt,
        "P1-01 + P1-02: unavailable keystore must neither delete encrypted ckpt nor overwrite with plaintext"
    );
    let wal_path = opts_ok.history_dir.join(&tab_id).join("screen.wal");
    if wal_path.exists() {
        let wal_bytes = std::fs::read(&wal_path).unwrap();
        assert!(
            !wal_bytes
                .windows(b"MUST_NOT_WRITE_PLAINTEXT_9999".len())
                .any(|w| w == b"MUST_NOT_WRITE_PLAINTEXT_9999"),
            "P1-02: paused writer must never leak plaintext into screen.wal"
        );
    }

    // 3. Restart once Keychain/keystore recovers: original encrypted history hydrates cleanly!
    {
        let mgr3 = ServerManager::new(opts_ok).expect("mgr3");
        assert!(!mgr3.is_history_encryption_paused());
        let text = mgr3
            .tab_session(&tab_id)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        assert!(
            text.contains("KEEP_ENCRYPTED_SECRET_4242"),
            "P1-01: encrypted history preserved during keystore outage must recover cleanly; got: {text:?}"
        );
        mgr3.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_pty_generation_isolates_stale_writes_and_output_across_restart() {
    let tmp = TempDirGuard::new("p1-03-pty-gen");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("mgr");
    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;

    let tab_id = mgr.workspaces_snapshot().1[0].id.clone();
    let tab = mgr.tab_session(&tab_id).unwrap();
    let old_gen = tab.current_pty_gen();

    // Restart tab -> bumps generation strictly beyond `old_gen`.
    mgr.process_client_control(
        cid,
        ClientControl::RestartTab {
            tab_id: tab_id.clone(),
        },
    )
    .await
    .unwrap();
    let new_gen = tab.current_pty_gen();
    assert!(new_gen > old_gen);

    let mut tap = tab.install_pty_write_tap();
    // Stale old-gen write must be rejected and never reach the new PTY handle or tap.
    tab.enqueue_pty_write_for_gen(old_gen, b"STALE_OLD_GEN_INPUT\r".to_vec());
    tab.enqueue_pty_write_for_gen(new_gen, b"FRESH_NEW_GEN_INPUT\r".to_vec());

    let got = tokio::time::timeout(Duration::from_millis(400), tap.recv())
        .await
        .expect("fresh write must arrive")
        .expect("tap open");
    assert_eq!(got, b"FRESH_NEW_GEN_INPUT\r");
    assert!(tap.try_recv().is_err(), "stale write must have been dropped");

    // Stale old-gen output must be rejected and never pollute post-restart terminal buffer.
    let stale_events = tab.process_pty_output_for_gen(old_gen, b"STALE_OLD_OUTPUT_XYZ\r\n".to_vec());
    assert!(stale_events.is_empty());
    let text = tab.viewport_plain_text().unwrap();
    assert!(
        !text.contains("STALE_OLD_OUTPUT_XYZ"),
        "stale old-gen output must never appear after restart divider"
    );

    mgr.shutdown();
}

#[test]
fn test_closed_tabs_concurrent_close_and_reopen_pop_matching_removes_by_id() {
    use dorat_server::closed_tabs::{ClosedLocalTabs, ClosedTabEntry};

    let mut stack = ClosedLocalTabs::new();
    let make_entry = |title: &str, payload_len: usize| ClosedTabEntry {
        entry_id: 0,
        workspace_id: "ws1".to_string(),
        tab_index: 0,
        custom_title: Some(title.to_string()),
        cwd: None,
        cols: 80,
        rows: 25,
        scrollback_ckpt: vec![0xAA; payload_len],
    };

    let id_a = stack.push(make_entry("Tab A", 128));
    // Client 1 peeks A before Client 2 closes Tab B on top.
    let peeked_a = stack.peek().unwrap().entry_id;
    assert_eq!(peeked_a, id_a);

    let id_b = stack.push(make_entry("Tab B", 256));
    assert_eq!(stack.len(), 2);
    assert_eq!(stack.total_bytes(), 384);

    // Client 1 finishes reopening A and calls pop_matching(id_a): must remove A even though B is on top!
    let popped = stack.pop_matching(id_a).expect("P2-01: must remove reopened entry A by id");
    assert_eq!(popped.custom_title.as_deref(), Some("Tab A"));
    assert_eq!(stack.len(), 1);
    assert_eq!(stack.total_bytes(), 256);
    assert_eq!(stack.peek().unwrap().entry_id, id_b);
    assert!(stack.pop_matching(id_a).is_none(), "A must never be reopened twice");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_initial_command_cancelled_when_user_types_before_fallback() {
    let tmp = TempDirGuard::new("p2-05-user-typing-cancels");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();
    let mgr = ServerManager::new(opts).expect("mgr");
    mgr.set_initial_command_fallback_delay(Duration::from_millis(120));

    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;
    let ws_id = mgr.workspaces_snapshot().0[0].id.clone();

    mgr.process_client_control(
        cid,
        ClientControl::CreateTab {
            workspace_id: ws_id,
            source_tab_id: None,
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: Some("TypeCancel".to_string()),
            initial_command: Some("echo should-not-interleave".to_string()),
        },
    )
    .await
    .unwrap();
    let tab_id = mgr
        .workspaces_snapshot()
        .1
        .into_iter()
        .find(|t| t.custom_title.as_deref() == Some("TypeCancel"))
        .unwrap()
        .id;
    let tab = mgr.tab_session(&tab_id).unwrap();
    let mut tap = tab.install_pty_write_tap();

    // User types manually before fallback fires -> cancels pending initial_command.
    mgr.process_client_frame(
        cid,
        WireFrame::PtyInput {
            tab_id: tab_id.clone(),
            data: Bytes::from_static(b"ls\r"),
        },
    )
    .await
    .unwrap();

    let first = tokio::time::timeout(Duration::from_millis(200), tap.recv())
        .await
        .expect("manual input arrives")
        .expect("tap open");
    assert_eq!(first, b"ls\r");

    // Wait past fallback delay: delayed initial command must NOT fire.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        tap.try_recv().is_err(),
        "P2-05: user input must cancel pending initial command so it never interleaves"
    );
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_p1_1_and_p2_4_in_process_encryption_recovery_and_plaintext_switch_preserve_history() {
    use dorat_core::history_crypto::KeyStoreMode;

    let tmp = TempDirGuard::new("p1-1-p2-4-inproc");
    let opts_ok = tmp.opts();
    std::fs::write(
        &opts_ok.config_path,
        "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = true\n",
    )
    .unwrap();

    // 1. Create two tabs (`tab_dormant` and `tab_hydrated`), write encrypted output, and shut down.
    let (tab_dormant, tab_hydrated);
    {
        let mgr1 = ServerManager::new(opts_ok.clone()).expect("mgr1");
        let (ws_list, tabs, _) = mgr1.workspaces_snapshot();
        tab_dormant = tabs[0].id.clone();
        let (cid, mut out) = mgr1.register_client(true, None);
        send_local_hello(&mgr1, cid, &mut out).await;
        mgr1.process_client_control(
            cid,
            ClientControl::CreateTab {
                workspace_id: ws_list[0].id.clone(),
                source_tab_id: None,
                cwd: None,
                cols: Some(80),
                rows: Some(25),
                cell_w_px: Some(8),
                cell_h_px: Some(16),
                custom_title: Some("Hydrated".to_string()),
                initial_command: None,
            },
        )
        .await
        .unwrap();
        tab_hydrated = mgr1
            .workspaces_snapshot()
            .1
            .into_iter()
            .find(|t| t.custom_title.as_deref() == Some("Hydrated"))
            .unwrap()
            .id;

        mgr1.inject_tab_output(&tab_dormant, b"DORMANT_SECRET_1111\r\n".to_vec());
        mgr1.inject_tab_output(&tab_hydrated, b"HYDRATED_SECRET_2222\r\n".to_vec());
        mgr1.shutdown();
    }
    let dormant_ckpt_path = opts_ok.history_dir.join(&tab_dormant).join("screen.ckpt.zlib");
    let hydrated_ckpt_path = opts_ok.history_dir.join(&tab_hydrated).join("screen.ckpt.zlib");
    let orig_dormant_ckpt = std::fs::read(&dormant_ckpt_path).expect("dormant ckpt exists");
    let orig_hydrated_ckpt = std::fs::read(&hydrated_ckpt_path).expect("hydrated ckpt exists");

    // 2. Restart with KeyStoreMode::Unavailable (paused). Hydrate `tab_hydrated` during outage;
    //    leave `tab_dormant` untouched. Recover key store IN-PROCESS and call reload_config().
    let mut opts_unavail = opts_ok.clone();
    opts_unavail.history_key_store = KeyStoreMode::Unavailable;
    {
        let mgr2 = ServerManager::new(opts_unavail.clone()).expect("mgr2");
        assert!(mgr2.is_history_encryption_paused());
        let text = mgr2
            .tab_session(&tab_hydrated)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        assert!(!text.contains("HYDRATED_SECRET_2222"));

        // Recover key store in-process and trigger an unrelated config reload.
        mgr2.set_history_key_store_mode_for_test(KeyStoreMode::FileOnly);
        mgr2.reload_config().await;
        assert!(!mgr2.is_history_encryption_paused());

        // Emit new output into `tab_hydrated` and shut down: preserved encrypted disk history
        // for BOTH dormant and hydrated-during-outage tabs must remain intact!
        mgr2.inject_tab_output(&tab_hydrated, b"POST_RECOVER_NO_CLOBBER\r\n".to_vec());
        mgr2.shutdown();
    }
    assert_eq!(
        std::fs::read(&dormant_ckpt_path).expect("dormant ckpt preserved"),
        orig_dormant_ckpt,
        "P1-1: in-process recovery reload_config must NOT delete dormant encrypted history"
    );
    assert_eq!(
        std::fs::read(&hydrated_ckpt_path).expect("hydrated ckpt preserved"),
        orig_hydrated_ckpt,
        "P1-1: in-process recovery reload_config must NOT overwrite hydrated-during-outage encrypted history"
    );

    // 3. P1-1 + P2-4: Start unavailable again, hydrate `tab_hydrated`, then switch config to
    //    plaintext (`encrypt_scrollback = false`) and compact/shutdown -> encrypted checkpoints
    //    MUST NOT be deleted or overwritten by plaintext!
    {
        let mgr3 = ServerManager::new(opts_unavail).expect("mgr3");
        assert!(mgr3.is_history_encryption_paused());
        let _ = mgr3
            .tab_session(&tab_hydrated)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        std::fs::write(
            &opts_ok.config_path,
            "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = false\n",
        )
        .unwrap();
        mgr3.reload_config().await;
        mgr3.inject_tab_output(&tab_hydrated, b"PLAINTEXT_MUST_NOT_OVERWRITE\r\n".to_vec());
        mgr3.shutdown();
    }
    assert_eq!(
        std::fs::read(&dormant_ckpt_path).expect("dormant ckpt preserved after plaintext switch"),
        orig_dormant_ckpt,
        "P1-1 + P2-4: switching to plaintext while paused must preserve dormant encrypted history"
    );
    assert_eq!(
        std::fs::read(&hydrated_ckpt_path).expect("hydrated ckpt preserved after plaintext switch"),
        orig_hydrated_ckpt,
        "P2-4: plaintext compaction must not overwrite unreadable encrypted checkpoint"
    );

    // 4. Restart with healthy key store: both tabs decrypt and recover their original content!
    {
        let mgr4 = ServerManager::new(opts_ok).expect("mgr4");
        let text_d = mgr4
            .tab_session(&tab_dormant)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        let text_h = mgr4
            .tab_session(&tab_hydrated)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        assert!(text_d.contains("DORMANT_SECRET_1111"), "dormant lost: {text_d:?}");
        assert!(text_h.contains("HYDRATED_SECRET_2222"), "hydrated lost: {text_h:?}");
        mgr4.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_p1_2_key_error_matrix_preserves_encrypted_history() {
    use dorat_core::history_crypto::KeyStoreMode;

    let tmp = TempDirGuard::new("p1-2-key-err-matrix");
    let opts = tmp.opts();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = true\n",
    )
    .unwrap();

    let tab_id;
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("mgr1");
        tab_id = mgr1.workspaces_snapshot().1[0].id.clone();
        mgr1.inject_tab_output(&tab_id, b"MATRIX_SECRET_7777\r\n".to_vec());
        mgr1.shutdown();
    }
    let key_path = opts.state_dir.join(".scrollback_key");
    let ckpt_path = opts.history_dir.join(&tab_id).join("screen.ckpt.zlib");
    let valid_key = std::fs::read(&key_path).expect("valid key");
    let orig_ckpt = std::fs::read(&ckpt_path).expect("valid encrypted ckpt");

    // Disable encrypt_scrollback so startup doesn't overwrite keyfile while hydration runs get_existing().
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = false\n",
    )
    .unwrap();

    // Case 1: KeyStore error (invalid-length .scrollback_key) -> must preserve encrypted ckpt.
    std::fs::write(&key_path, b"short-key").unwrap();
    {
        let mgr = ServerManager::new(opts.clone()).expect("mgr short key");
        let _ = mgr.tab_session(&tab_id).unwrap().viewport_plain_text().unwrap();
        mgr.shutdown();
    }
    assert_eq!(
        std::fs::read(&ckpt_path).expect("ckpt preserved on invalid-length keyfile"),
        orig_ckpt
    );

    // Case 2: Io error (.scrollback_key replaced with a directory) -> must preserve encrypted ckpt.
    std::fs::remove_file(&key_path).unwrap();
    std::fs::create_dir(&key_path).unwrap();
    {
        let mgr = ServerManager::new(opts.clone()).expect("mgr io key err");
        let _ = mgr.tab_session(&tab_id).unwrap().viewport_plain_text().unwrap();
        mgr.shutdown();
    }
    assert_eq!(
        std::fs::read(&ckpt_path).expect("ckpt preserved on keyfile Io error"),
        orig_ckpt
    );
    std::fs::remove_dir(&key_path).unwrap();

    // Case 3: KeyUnavailable -> must preserve encrypted ckpt.
    let mut opts_unavail = opts.clone();
    opts_unavail.history_key_store = KeyStoreMode::Unavailable;
    {
        let mgr = ServerManager::new(opts_unavail).expect("mgr unavail");
        let _ = mgr.tab_session(&tab_id).unwrap().viewport_plain_text().unwrap();
        mgr.shutdown();
    }
    assert_eq!(
        std::fs::read(&ckpt_path).expect("ckpt preserved on KeyUnavailable"),
        orig_ckpt
    );

    // Restore valid key -> original encrypted history replays cleanly!
    std::fs::write(&key_path, &valid_key).unwrap();
    {
        let mgr_ok = ServerManager::new(opts).expect("mgr ok");
        let text = mgr_ok
            .tab_session(&tab_id)
            .unwrap()
            .viewport_plain_text()
            .unwrap();
        assert!(
            text.contains("MATRIX_SECRET_7777"),
            "P1-2: history preserved across key error matrix must replay cleanly; got: {text:?}"
        );
        mgr_ok.shutdown();
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_p2_3_transient_io_error_preserves_checkpoint_and_recovers() {
    use std::os::unix::fs::PermissionsExt;

    // Skip if running as root (chmod 0000 does not block root reads on POSIX).
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let tmp = TempDirGuard::new("p2-3-transient-io");
    let opts = tmp.opts();
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = false\n",
    )
    .unwrap();

    let tab_id;
    {
        let mgr1 = ServerManager::new(opts.clone()).expect("mgr1");
        tab_id = mgr1.workspaces_snapshot().1[0].id.clone();
        mgr1.inject_tab_output(&tab_id, b"TRANSIENT_IO_SURVIVOR_5555\r\n".to_vec());
        mgr1.shutdown();
    }
    let ckpt_path = opts.history_dir.join(&tab_id).join("screen.ckpt.zlib");
    let orig_ckpt = std::fs::read(&ckpt_path).expect("ckpt exists");

    // Simulate transient EACCES during cold start & hydration.
    std::fs::set_permissions(&ckpt_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    {
        let mgr2 = ServerManager::new(opts.clone()).expect("mgr2");
        let _ = mgr2.tab_session(&tab_id).unwrap().viewport_plain_text().unwrap();
        mgr2.inject_tab_output(&tab_id, b"MUST_NOT_CLOBBER_CKPT\r\n".to_vec());
        mgr2.shutdown();
    }

    // Restore permissions and verify the checkpoint was neither deleted nor overwritten.
    std::fs::set_permissions(&ckpt_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        std::fs::read(&ckpt_path).expect("ckpt still exists after transient EACCES"),
        orig_ckpt,
        "P2-3: transient I/O error must neither delete nor overwrite valid checkpoint"
    );

    let mgr3 = ServerManager::new(opts).expect("mgr3");
    let text = mgr3
        .tab_session(&tab_id)
        .unwrap()
        .viewport_plain_text()
        .unwrap();
    assert!(
        text.contains("TRANSIENT_IO_SURVIVOR_5555"),
        "P2-3: recovered checkpoint must replay cleanly; got: {text:?}"
    );
    mgr3.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_p2_5_paused_encryption_auto_recovers_with_backoff_and_notifies_client() {
    use dorat_core::history_crypto::KeyStoreMode;

    let tmp = TempDirGuard::new("p2-5-backoff-recover");
    let mut opts = tmp.opts();
    opts.history_key_store = KeyStoreMode::Unavailable;
    std::fs::write(
        &opts.config_path,
        "shell = \"/bin/sh\"\n[history]\nenabled = true\nencrypt_scrollback = true\n",
    )
    .unwrap();

    let mgr = ServerManager::new(opts).expect("mgr paused");
    assert!(mgr.is_history_encryption_paused());

    // Connecting a local client while paused receives HistoryEncryptionStatus { paused: true }.
    // Send Hello directly (without `send_local_hello`, which drains initial frames).
    let (cid, mut out) = mgr.register_client(true, None);
    mgr.process_client_control(
        cid,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::LocalDesktop,
            vt_build_id: Some(vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let initial_ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        initial_ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::HistoryEncryptionStatus { paused: true })),
        "P2-5: local client must receive HistoryEncryptionStatus(paused=true) on Hello; got: {initial_ctrls:?}"
    );

    // Flip key store back to healthy WITHOUT calling reload_config(), and shorten backoff.
    mgr.set_history_key_store_mode_for_test(KeyStoreMode::FileOnly);
    mgr.set_history_encryption_retry_backoff_for_test(Duration::from_millis(15));

    // Wait for background backoff retry to automatically recover and broadcast paused=false.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_resumed = false;
    while Instant::now() < deadline {
        for ctrl in extract_controls(&drain_available_frames(&mut out)) {
            if matches!(ctrl, ServerControl::HistoryEncryptionStatus { paused: false }) {
                saw_resumed = true;
            }
        }
        if saw_resumed && !mgr.is_history_encryption_paused() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        !mgr.is_history_encryption_paused(),
        "P2-5: background backoff retry must automatically resume encrypted history persistence"
    );
    assert!(
        saw_resumed,
        "P2-5: server must broadcast HistoryEncryptionStatus(paused=false) on recovery"
    );
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_p2_1_bel_and_osc9_flood_keeps_clients_connected_and_bounds_notifications() {
    let tmp = TempDirGuard::new("p2-1-bel-osc9-flood");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let mgr = ServerManager::new(opts).expect("mgr");
    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;
    let tab_id = mgr.workspaces_snapshot().1[0].id.clone();
    mgr.process_client_control(
        cid,
        ClientControl::SetFocus {
            tab_id: Some(tab_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    // 1. Single-batch flood of 5,000 BEL bytes (`\x07`): must NOT evict client!
    mgr.inject_tab_output(&tab_id, vec![0x07u8; 5000]);
    let bel_ctrls = extract_controls(&drain_available_frames(&mut out));
    let bel_attns = bel_ctrls
        .iter()
        .filter(|c| matches!(c, ServerControl::TabAttention { attention: true, .. }))
        .count();
    let bel_notifs = bel_ctrls
        .iter()
        .filter(|c| matches!(c, ServerControl::DesktopNotification { .. }))
        .count();
    assert_eq!(bel_attns, 1, "P2-1: 5000 BEL flood must emit at most 1 TabAttention(true)");
    assert_eq!(bel_notifs, 1, "P2-1: 5000 BEL flood must emit at most 1 DesktopNotification");

    // 2. Single-batch flood of 5,000 OSC 9 notifications: must NOT evict client or spam!
    let mut osc9_flood = Vec::with_capacity(5000 * 12);
    for _ in 0..5000 {
        osc9_flood.extend_from_slice(b"\x1b]9;spam\x07");
    }
    mgr.inject_tab_output(&tab_id, osc9_flood);
    let osc9_ctrls = extract_controls(&drain_available_frames(&mut out));
    let osc9_attns = osc9_ctrls
        .iter()
        .filter(|c| matches!(c, ServerControl::TabAttention { attention: true, .. }))
        .count();
    let osc9_notifs = osc9_ctrls
        .iter()
        .filter(|c| matches!(c, ServerControl::DesktopNotification { .. }))
        .count();
    assert_eq!(
        osc9_attns, 0,
        "P2-1: already-true attention must not rebroadcast TabAttention(true)"
    );
    assert_eq!(
        osc9_notifs, 1,
        "P2-1: 5000 OSC 9 flood must be rate-limited to 1 DesktopNotification"
    );

    // 3. Verify client is still alive & connected by sending a Ping and receiving Pong.
    mgr.process_client_control(cid, ClientControl::Ping { nonce: 4242 })
        .await
        .unwrap();
    let ping_ctrls = extract_controls(&drain_available_frames(&mut out));
    assert!(
        ping_ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::Pong { nonce: 4242 })),
        "P2-1: client must remain online after BEL + OSC 9 floods; got: {ping_ctrls:?}"
    );
    mgr.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_move_tab_to_workspace_preserves_live_pty_and_persists_state() {
    let tmp = TempDirGuard::new("move-tab-to-ws");
    let opts = tmp.opts();
    std::fs::write(&opts.config_path, "shell = \"/bin/sh\"\n").unwrap();

    let mgr = ServerManager::new(opts.clone()).expect("mgr");
    let (cid, mut out) = mgr.register_client(true, None);
    send_local_hello(&mgr, cid, &mut out).await;

    let (ws_list0, tabs0, _) = mgr.workspaces_snapshot();
    let ws1_id = ws_list0[0].id.clone();
    let tab1_id = tabs0[0].id.clone();

    // Create a second workspace ws2 and rename tab1 so we verify metadata + live session survive.
    mgr.process_client_control(
        cid,
        ClientControl::RenameTab {
            tab_id: tab1_id.clone(),
            custom_title: Some("MigratedTab".to_string()),
        },
    )
    .await
    .unwrap();
    mgr.process_client_control(
        cid,
        ClientControl::CreateWorkspace {
            name: Some("TargetWS".to_string()),
            color: "#a6e3a1".to_string(),
            icon: "rocket".to_string(),
            cwd: None,
            cols: Some(80),
            rows: Some(25),
            cell_w_px: Some(8),
            cell_h_px: Some(16),
            custom_title: None,
            initial_command: None,
        },
    )
    .await
    .unwrap();
    let ws2_id = mgr
        .workspaces_snapshot()
        .0
        .into_iter()
        .find(|w| w.id != ws1_id)
        .expect("ws2")
        .id;

    mgr.process_client_control(
        cid,
        ClientControl::SetFocus {
            tab_id: Some(tab1_id.clone()),
            focused: true,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut out);

    // Move tab1 from ws1 -> ws2 via ClientControl::MoveTabToWorkspace.
    mgr.process_client_control(
        cid,
        ClientControl::MoveTabToWorkspace {
            tab_id: tab1_id.clone(),
            target_workspace_id: ws2_id.clone(),
        },
    )
    .await
    .unwrap();

    let ctrls = extract_controls(&drain_available_frames(&mut out));
    let snap = ctrls
        .iter()
        .rev()
        .find_map(|c| match c {
            ServerControl::StateSnapshot {
                workspaces, tabs, ..
            } => Some((workspaces.clone(), tabs.clone())),
            _ => None,
        })
        .expect("MoveTabToWorkspace must broadcast StateSnapshot");

    let ws1 = snap.0.iter().find(|w| w.id == ws1_id).unwrap();
    let ws2 = snap.0.iter().find(|w| w.id == ws2_id).unwrap();
    assert!(ws1.tab_ids.is_empty(), "ws1 must now be empty");
    assert!(
        ws2.tab_ids.contains(&tab1_id),
        "ws2 must contain moved tab1"
    );
    assert_eq!(ws2.last_active_tab_id.as_deref(), Some(tab1_id.as_str()));
    let moved_meta = snap.1.iter().find(|t| t.id == tab1_id).unwrap();
    assert_eq!(moved_meta.workspace_id, ws2_id);
    assert_eq!(moved_meta.custom_title.as_deref(), Some("MigratedTab"));

    // Verify persisted state.json has tab1 inside ws2.
    let (reloaded, _) =
        dorat_core::workspace::WorkspaceStore::load_all_state(&opts.history_dir.join("state.json"))
            .expect("load_all_state");
    assert_eq!(reloaded.tab(&tab1_id).unwrap().workspace_id, ws2_id);
    assert!(reloaded.workspace(&ws2_id).unwrap().tab_ids.contains(&tab1_id));

    mgr.shutdown();
}

#[tokio::test]
async fn test_remote_host_config_sync_persistence_and_authorization() {
    use dorat_core::config::{NotificationPolicy, SshHostConfig, TaskFamily, load_config_lenient};
    use dorat_core::protocol::RemoteHostConfigPatch;

    let tmp = TempDirGuard::new("remote-host-cfg");
    let opts = tmp.opts();
    let config_path = opts.config_path.clone();
    std::fs::write(
        &config_path,
        r#"
shell = "/bin/zsh"
scrollback_max_bytes = 12582912

[history]
enabled = true
encrypt_scrollback = false
screen_max_lines = 6000
shell_max_entries = 2500

[notifications]
agent_policy = "blocked_only"
task_policy = "blocked_and_done"
include_prompt_summary = true

[tasks]
enabled = true
tests = true

[[ssh_hosts]]
title = "Remote Prod"
command = "ssh deploy@prod.internal"
"#,
    )
    .unwrap();

    let mgr = ServerManager::new(opts.clone()).expect("ServerManager::new");

    // 1. RemoteDesktop Hello receives Welcome.host_config populated from server config.toml.
    let (rd_id, mut rd_out) = mgr.register_client(false, Some("tok-rd".to_string()));
    mgr.process_client_control(
        rd_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::RemoteDesktop,
            vt_build_id: Some(dorat_vt::vt_build_id().to_string()),
            supports_snapshot: true,
            dark: Some(true),
            supports_compression: true,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();

    let init_ctrls = extract_controls(&drain_available_frames(&mut rd_out));
    let welcome_hc = init_ctrls
        .iter()
        .find_map(|c| match c {
            ServerControl::Welcome { host_config, .. } => host_config.as_deref().cloned(),
            _ => None,
        })
        .expect("Welcome must include host_config");
    assert_eq!(welcome_hc.shell.as_deref(), Some("/bin/zsh"));
    assert_eq!(welcome_hc.scrollback_max_bytes, 12 * 1024 * 1024);
    assert_eq!(welcome_hc.ssh_hosts.len(), 1);
    assert_eq!(welcome_hc.ssh_hosts[0].title, "Remote Prod");
    assert_eq!(
        welcome_hc.history_dir_display.as_deref(),
        Some(opts.history_dir.display().to_string().as_str())
    );

    // 2. Web client attempting UpdateHostConfig is rejected with `forbidden`.
    let (web_id, mut web_out) = mgr.register_client(false, Some("tok-web".to_string()));
    mgr.process_client_control(
        web_id,
        ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_kind: ClientKind::Web,
            vt_build_id: Some("web".to_string()),
            supports_snapshot: false,
            dark: Some(true),
            supports_compression: false,
            initial_attach_size: None,
        },
    )
    .await
    .unwrap();
    let _ = drain_available_frames(&mut web_out);
    mgr.process_client_control(
        web_id,
        ClientControl::UpdateHostConfig {
            patches: vec![RemoteHostConfigPatch::HistoryEnabled(false)],
        },
    )
    .await
    .unwrap();
    let web_ctrls = extract_controls(&drain_available_frames(&mut web_out));
    assert!(
        web_ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::Error { code, .. } if code == "forbidden")),
        "Web UpdateHostConfig must be rejected with forbidden; got {web_ctrls:?}"
    );

    // 3. RemoteDesktop sending invalid patch is rejected atomically without modifying config.toml.
    mgr.process_client_control(
        rd_id,
        ClientControl::UpdateHostConfig {
            patches: vec![RemoteHostConfigPatch::Shell(Some("/bin/zsh\nwhoami".into()))],
        },
    )
    .await
    .unwrap();
    let bad_ctrls = extract_controls(&drain_available_frames(&mut rd_out));
    assert!(
        bad_ctrls.iter().any(|c| matches!(
            c,
            ServerControl::Error { code, message, .. }
                if code == "invalid_config"
                    && message == "shell path must not contain control characters"
        )),
        "Invalid patch must return invalid_config; got {bad_ctrls:?}"
    );

    mgr.process_client_control(
        rd_id,
        ClientControl::UpdateHostConfig {
            patches: (0..=dorat_core::protocol::MAX_REMOTE_HOST_CONFIG_PATCHES)
                .map(|_| RemoteHostConfigPatch::HistoryEnabled(false))
                .collect(),
        },
    )
    .await
    .unwrap();
    let batch_ctrls = extract_controls(&drain_available_frames(&mut rd_out));
    assert!(
        batch_ctrls.iter().any(|c| matches!(
            c,
            ServerControl::Error { code, message, .. }
                if code == "invalid_config"
                    && message == &format!(
                        "UpdateHostConfig patch batch exceeds maximum ({})",
                        dorat_core::protocol::MAX_REMOTE_HOST_CONFIG_PATCHES
                    )
        )),
        "Oversized batch must return invalid_config; got {batch_ctrls:?}"
    );

    // 4. RemoteDesktop updating A-class settings persists to server config.toml and broadcasts HostConfigChanged.
    mgr.process_client_control(
        rd_id,
        ClientControl::UpdateHostConfig {
            patches: vec![
                RemoteHostConfigPatch::Shell(Some("/bin/fish".to_string())),
                RemoteHostConfigPatch::ScrollbackMaxBytes(4 * 1024 * 1024),
                RemoteHostConfigPatch::HistoryEnabled(false),
                RemoteHostConfigPatch::AgentNotificationPolicy(NotificationPolicy::Off),
                RemoteHostConfigPatch::TaskFamilyEnabled {
                    family: TaskFamily::Tests,
                    enabled: false,
                },
                RemoteHostConfigPatch::SshHosts(vec![
                    SshHostConfig {
                        title: "Remote Prod".to_string(),
                        command: "ssh deploy@prod.internal".to_string(),
                    },
                    SshHostConfig {
                        title: "Remote DB".to_string(),
                        command: "ssh db@10.0.0.5".to_string(),
                    },
                ]),
            ],
        },
    )
    .await
    .unwrap();

    let rd_after = extract_controls(&drain_available_frames(&mut rd_out));
    let changed = rd_after
        .iter()
        .find_map(|c| match c {
            ServerControl::HostConfigChanged { config } => Some(config.clone()),
            _ => None,
        })
        .expect("UpdateHostConfig must broadcast HostConfigChanged");
    assert_eq!(changed.shell.as_deref(), Some("/bin/fish"));
    assert_eq!(changed.scrollback_max_bytes, 4 * 1024 * 1024);
    assert!(!changed.history.enabled);
    assert_eq!(changed.notifications.agent_policy, NotificationPolicy::Off);
    assert!(!changed.tasks.tests);
    assert_eq!(changed.ssh_hosts.len(), 2);
    assert_eq!(changed.ssh_hosts[1].title, "Remote DB");

    // Verify server config.toml persisted all updates on disk.
    let (disk_cfg, warnings) = load_config_lenient(&config_path);
    assert!(warnings.is_empty(), "unexpected config warnings: {warnings:?}");
    assert_eq!(disk_cfg.shell.as_deref(), Some("/bin/fish"));
    assert_eq!(disk_cfg.scrollback_max_bytes, 4 * 1024 * 1024);
    assert!(!disk_cfg.history.enabled);
    assert_eq!(disk_cfg.notifications.agent_policy, NotificationPolicy::Off);
    assert!(!disk_cfg.tasks.tests);
    assert_eq!(disk_cfg.ssh_hosts.len(), 2);

    // 5. RemoteDesktop is authorized to run ClearHistoryCache on the host.
    mgr.process_client_control(rd_id, ClientControl::ClearHistoryCache)
        .await
        .unwrap();
    let clear_ctrls = extract_controls(&drain_available_frames(&mut rd_out));
    assert!(
        !clear_ctrls
            .iter()
            .any(|c| matches!(c, ServerControl::Error { code, .. } if code == "forbidden")),
        "RemoteDesktop ClearHistoryCache must be permitted; got {clear_ctrls:?}"
    );

    mgr.shutdown();
}
