use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use dorat_client::{
    ChromeLayout, ChromeViewState, ClientAction, ClientRuntime, ClientViewError, Endpoint,
    HitTarget, MAX_BACKGROUND_LRU_REPLICAS, MAX_LIVE_REPLICAS, PlatformChrome, PopoverAction,
    PopoverKind, WindowSessionView, box_drawing_rects, build_scene, is_box_drawing_or_block,
    is_powerline,
};
use dorat_core::Rgb;
use dorat_core::config::Config;
use dorat_core::protocol::{
    ClientControl, ClientKind, PROTOCOL_VERSION, ResizeReason, ServerControl, SnapshotPhase,
    TabGridSize, WireFrame,
};
use dorat_core::security::normalize_remote_host;
use dorat_core::theme::{SelectionColor, derive_chrome_palette, resolve_theme_spec};
use dorat_core::workspace::{TabExitState, TabMeta, Workspace};
use dorat_vt::{
    KeyAction, KeyInput, Mods, MouseAction, MouseButton, MouseInput, Terminal, TerminalConfig,
    ThemeColors, default_palette_256, vt_build_id,
};

fn make_tab(id: &str, ws_id: &str, title: &str) -> TabMeta {
    TabMeta {
        id: id.to_string(),
        workspace_id: ws_id.to_string(),
        title: title.to_string(),
        custom_title: None,
        cwd: None,
        exit_state: TabExitState::Running,
        attention: false,
    }
}

fn make_workspace(id: &str, name: Option<&str>, tabs: &[&str]) -> Workspace {
    Workspace {
        id: id.to_string(),
        name: name.map(str::to_string),
        color: "#89b4fa".to_string(),
        icon: "terminal".to_string(),
        tab_ids: tabs.iter().map(|s| (*s).to_string()).collect(),
        last_active_tab_id: tabs.first().map(|s| (*s).to_string()),
    }
}

fn make_server_snapshot_terminal(label: &str) -> (Terminal, dorat_vt::FramedSnapshot) {
    let mut server = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 25,
            cell_w_px: 8,
            cell_h_px: 16,
            scrollback_max_bytes: 2 * 1024 * 1024,
            continuation_max_bytes: 65536,
            resize_pull_scrollback: false,
            enable_write_pty: true,
            is_dark: true,
        },
        None,
    )
    .expect("create server terminal");

    // Apply a distinct dark server theme (#101218 bg, #eeeeee fg).
    let palette = default_palette_256();
    server
        .apply_default_theme(&ThemeColors {
            fg: dorat_vt::Rgb::new(0xEE, 0xEE, 0xEE),
            bg: dorat_vt::Rgb::new(0x10, 0x12, 0x18),
            cursor: None,
            palette,
            is_dark: true,
        })
        .unwrap();

    // Generate scrollback pages so history_ranges is non-empty.
    for i in 0..260 {
        server.vt_write(format!("{label}-history-line-{i:04}\r\n").as_bytes());
    }
    // Dynamic OSC 10 foreground override (#112233) + mid-CSI sequence!
    server.vt_write(b"\x1b]10;#112233\x07");
    server.vt_write(format!("{label}:").as_bytes());
    server.vt_write(b"\x1b[38;2;40;50");

    let snap = server.encode_snapshot_framed().expect("encode snapshot");
    (server, snap)
}

#[test]
fn test_remote_snapshot_reapplies_local_theme_preserving_dynamic_osc() {
    // Local remote-client config explicitly uses a LIGHT theme (Catppuccin Latte, bg #eff1f5).
    let local_cfg = Config {
        theme: "Catppuccin Latte".to_string(),
        ..Config::default()
    };
    let expected_local_theme = resolve_theme_spec("Catppuccin Latte", false, &[]);
    assert_eq!(expected_local_theme.background, Rgb::new(0xEF, 0xF1, 0xF5));

    let mut view = WindowSessionView::new(
        ClientKind::RemoteDesktop,
        local_cfg,
        false,
        Some("https://term.example.com".to_string()),
    );
    assert!(view.is_remote);

    // 1. Handshake Welcome with server options (e.g. Windows resize_pull_scrollback=false).
    let welcome = WireFrame::server_control(&ServerControl::Welcome {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: vt_build_id().to_string(),
        server_version: "0.1.0".to_string(),
        server_pid: 4242,
        resize_pull_scrollback: false,
        scrollback_max_bytes: 2 * 1024 * 1024,
        continuation_max_bytes: 65536,
        is_local: false,
        conpty_fallback: true,
        client_id: 7,
    })
    .unwrap();
    view.handle_server_frame(welcome).expect("handle welcome");
    assert!(!view.version_skew_notice);
    assert!(view.conpty_fallback);
    assert!(!view.resize_pull_scrollback);
    assert_eq!(view.scrollback_max_bytes, 2 * 1024 * 1024);

    // 2. StateSnapshot with 5 tabs so we can also test LRU cap <= 3.
    let ws = make_workspace("ws-1", Some("Work"), &["t1", "t2", "t3", "t4", "t5"]);
    let tabs = vec![
        make_tab("t1", "ws-1", "Tab 1"),
        make_tab("t2", "ws-1", "Tab 2"),
        make_tab("t3", "ws-1", "Tab 3"),
        make_tab("t4", "ws-1", "Tab 4"),
        make_tab("t5", "ws-1", "Tab 5"),
    ];
    let state_frame = WireFrame::server_control(&ServerControl::StateSnapshot {
        workspaces: vec![ws],
        tabs,
        tab_sizes: BTreeMap::new(),
    })
    .unwrap();
    let effects = view
        .handle_server_frame(state_frame)
        .expect("handle state snapshot");
    assert_eq!(view.viewed_tab_id.as_deref(), Some("t1"));
    assert!(effects.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::AttachTab { ref tab_id, prefer_snapshot: true, .. }) if tab_id == "t1"
    )));

    // 3. Deliver SnapshotPhase::Ready for t1 (from dark server with dynamic OSC 10 #112233).
    let (_server1, snap1) = make_server_snapshot_terminal("tab1");
    assert!(!snap1.history_ranges.is_empty(), "snapshot should have scrollback history");
    view.handle_server_frame(WireFrame::SnapshotChunk {
        tab_id: "t1".to_string(),
        sync_id: 1,
        snapshot_seq: 100,
        phase: SnapshotPhase::Ready,
        data: Bytes::copy_from_slice(snap1.ready_bytes()),
    })
    .expect("handle ready chunk");

    // Verify local light default bg was applied AND dynamic OSC 10 fg (#112233) survived!
    let frame_ready = view
        .active_render_frame()
        .expect("render frame")
        .expect("t1 frame present");
    assert_eq!(
        (
            frame_ready.default_bg.r,
            frame_ready.default_bg.g,
            frame_ready.default_bg.b
        ),
        (0xEF, 0xF1, 0xF5),
        "remote client must override .default background with local theme after READY"
    );
    assert_eq!(
        (
            frame_ready.default_fg.r,
            frame_ready.default_fg.g,
            frame_ready.default_fg.b
        ),
        (0x11, 0x22, 0x33),
        "dynamic OSC 10 foreground override must be preserved across local theme re-application"
    );

    // 4. Interleave live PtyOutput finishing the mid-CSI BEFORE delivering history chunks!
    view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 101,
        data: Bytes::from_static(b";60mLIVE"),
    })
    .expect("interleaved live PtyOutput during snapshot restore");

    for range in &snap1.history_ranges {
        view.handle_server_frame(WireFrame::SnapshotChunk {
            tab_id: "t1".to_string(),
            sync_id: 1,
            snapshot_seq: 100,
            phase: SnapshotPhase::HistoryRecord,
            data: Bytes::copy_from_slice(&snap1.raw[range.clone()]),
        })
        .expect("decode history chunk");
    }
    view.handle_server_frame(WireFrame::SnapshotChunk {
        tab_id: "t1".to_string(),
        sync_id: 1,
        snapshot_seq: 100,
        phase: SnapshotPhase::Finish,
        data: Bytes::new(),
    })
    .expect("finish snapshot");

    let frame_after = view
        .active_render_frame()
        .expect("render frame")
        .expect("t1 frame");
    let found_colored_live = frame_after.rows_data.iter().any(|row| {
        row.cells.iter().any(|c| {
            c.grapheme.as_slice() == ['L'] && c.fg == dorat_vt::Rgb::new(40, 50, 60)
        })
    });
    assert!(
        found_colored_live,
        "interleaved live PtyOutput must finish mid-CSI sequence cleanly"
    );
    assert!(
        view.replica_terminal("t1").unwrap().scrollback_rows() >= 100,
        "history records must restore scrollback"
    );

    // 5. Switch across t2, t3, t4, t5 -> verify LRU caps live replicas at <= 3 and emits DetachTab!
    let mut detached_tabs = Vec::new();
    for (idx, tid) in ["t2", "t3", "t4", "t5"].iter().enumerate() {
        let out = view.select_tab((*tid).to_string(), (960.0, 600.0), (8.0, 16.0));
        for f in out {
            if let Ok(Some(ClientControl::DetachTab { tab_id })) = f.parse_client_control() {
                detached_tabs.push(tab_id);
            }
        }
        let (_s, snap) = make_server_snapshot_terminal(tid);
        let eff = view
            .handle_server_frame(WireFrame::SnapshotChunk {
                tab_id: (*tid).to_string(),
                sync_id: (idx + 2) as u64,
                snapshot_seq: 10,
                phase: SnapshotPhase::Ready,
                data: Bytes::copy_from_slice(snap.ready_bytes()),
            })
            .expect("ready chunk");
        for f in eff.outbound {
            if let Ok(Some(ClientControl::DetachTab { tab_id })) = f.parse_client_control() {
                detached_tabs.push(tab_id);
            }
        }
        assert!(
            view.live_replica_count() <= MAX_LIVE_REPLICAS,
            "live replicas exceeded cap: {}",
            view.live_replica_count()
        );
        assert!(
            view.background_lru_len() <= MAX_BACKGROUND_LRU_REPLICAS,
            "background LRU exceeded cap: {}",
            view.background_lru_len()
        );
    }

    assert_eq!(view.live_replica_count(), 3);
    assert!(view.has_replica("t5"), "visible tab must stay resident");
    assert!(view.has_replica("t4"), "most-recent background tab in LRU");
    assert!(view.has_replica("t3"), "second-most-recent background tab in LRU");
    assert!(!view.has_replica("t1"), "oldest tab t1 must be evicted");
    assert!(!view.has_replica("t2"), "second oldest tab t2 must be evicted");
    assert_eq!(detached_tabs, vec!["t1".to_string(), "t2".to_string()]);
}

#[test]
fn test_topbar_exact_control_order_and_hit_testing() {
    let ws = make_workspace("ws-work", Some("Work"), &["t1", "t2"]);
    let mut state = ChromeViewState {
        workspaces: vec![ws],
        active_workspace_id: Some("ws-work".to_string()),
        tabs: vec![
            make_tab("t1", "ws-work", "Tab 1"),
            make_tab("t2", "ws-work", "Tab 2"),
        ],
        active_tab_id: Some("t1".to_string()),
        popover: PopoverKind::None,
        is_remote: false,
        remote_password_configured: false,
        ..ChromeViewState::default()
    };

    // ── macOS exact order: [●●●] [◈ Work ▾] [⚙] [Tab 1 ×] [Tab 2 ×] [drag gap] [+] ──
    let mac = ChromeLayout::compute(PlatformChrome::MacOs, 1200.0, 800.0, &state);
    let tl = mac.traffic_lights_rect.expect("macOS traffic lights rect");
    assert!(mac.caption_min.is_none());
    assert!(mac.caption_max.is_none());
    assert!(mac.caption_close.is_none());
    assert_eq!(mac.tabs.len(), 2);

    assert!(tl.right() <= mac.workspace_button.rect.x);
    assert!(mac.workspace_button.rect.right() <= mac.settings_button.rect.x);
    assert!(mac.settings_button.rect.right() <= mac.tabs[0].rect.x);
    assert!(mac.tabs[0].rect.right() <= mac.tabs[1].rect.x);
    assert!(mac.tabs[1].rect.right() <= mac.drag_gap_rect.x + 0.01);
    assert!(mac.drag_gap_rect.w > 50.0, "expected generous WindowDrag gap");
    assert!(mac.drag_gap_rect.right() <= mac.new_tab_button.rect.x + 0.01);

    let center = |r: dorat_client::RectF| (r.x + r.w * 0.5, r.y + r.h * 0.5);
    let (x, y) = center(tl);
    assert_eq!(mac.hit_test(x, y), HitTarget::TrafficLights);
    let (x, y) = center(mac.workspace_button.rect);
    assert_eq!(mac.hit_test(x, y), HitTarget::WorkspaceButton);
    let (x, y) = center(mac.settings_button.rect);
    assert_eq!(mac.hit_test(x, y), HitTarget::SettingsButton);
    assert_eq!(
        mac.hit_test(mac.tabs[0].rect.x + 12.0, mac.tabs[0].rect.y + 10.0),
        HitTarget::Tab("t1".to_string())
    );
    let (x, y) = center(mac.tabs[0].close_rect);
    assert_eq!(mac.hit_test(x, y), HitTarget::TabClose("t1".to_string()));
    let (x, y) = center(mac.tabs[1].close_rect);
    assert_eq!(mac.hit_test(x, y), HitTarget::TabClose("t2".to_string()));
    let (x, y) = center(mac.drag_gap_rect);
    assert_eq!(mac.hit_test(x, y), HitTarget::WindowDrag);
    let (x, y) = center(mac.new_tab_button.rect);
    assert_eq!(mac.hit_test(x, y), HitTarget::NewTabButton);
    let (x, y) = center(mac.terminal_viewport);
    assert_eq!(mac.hit_test(x, y), HitTarget::Terminal);

    // ── Windows exact order: [◈ Work ▾] [⚙] [Tab 1 ×] [Tab 2 ×] [drag gap] [+] [—][□][×] ──
    let win = ChromeLayout::compute(PlatformChrome::Windows, 1200.0, 800.0, &state);
    assert!(win.traffic_lights_rect.is_none());
    let c_min = win.caption_min.as_ref().expect("caption min");
    let c_max = win.caption_max.as_ref().expect("caption max");
    let c_close = win.caption_close.as_ref().expect("caption close");

    assert!(win.workspace_button.rect.x < 16.0);
    assert!(win.workspace_button.rect.right() <= win.settings_button.rect.x);
    assert!(win.settings_button.rect.right() <= win.tabs[0].rect.x);
    assert!(win.tabs[0].rect.right() <= win.tabs[1].rect.x);
    assert!(win.tabs[1].rect.right() <= win.drag_gap_rect.x + 0.01);
    assert!(win.drag_gap_rect.right() <= win.new_tab_button.rect.x + 0.01);
    assert!(win.new_tab_button.rect.right() <= c_min.rect.x);
    assert!(c_min.rect.right() <= c_max.rect.x + 0.01);
    assert!(c_max.rect.right() <= c_close.rect.x + 0.01);

    let (x, y) = center(c_min.rect);
    assert_eq!(win.hit_test(x, y), HitTarget::CaptionMin);
    let (x, y) = center(c_max.rect);
    assert_eq!(win.hit_test(x, y), HitTarget::CaptionMax);
    let (x, y) = center(c_close.rect);
    assert_eq!(win.hit_test(x, y), HitTarget::CaptionClose);

    // ── Local Settings popover: disabled remote toggle without password, has StopServer, no Fit ──
    state.popover = PopoverKind::Settings;
    let local_pop = ChromeLayout::compute(PlatformChrome::MacOs, 1200.0, 800.0, &state);
    let pop = local_pop.popover.as_ref().expect("settings popover");
    let toggle_btn = pop
        .items
        .iter()
        .find(|i| i.target == HitTarget::PopoverItem(PopoverAction::ToggleRemoteServer))
        .expect("local settings has remote toggle");
    assert!(!toggle_btn.enabled, "remote toggle must be disabled when password empty");
    let (x, y) = center(toggle_btn.rect);
    assert_eq!(
        local_pop.hit_test(x, y),
        HitTarget::PopoverBackground,
        "clicking disabled remote toggle must not fire ToggleRemoteServer"
    );
    assert!(pop.items.iter().any(|i| i.target == HitTarget::PopoverItem(PopoverAction::StopServerRequest)));
    assert!(!pop.items.iter().any(|i| i.target == HitTarget::PopoverItem(PopoverAction::FitRemotePty)));

    // With password configured + 2-step stop confirm active:
    state.remote_password_configured = true;
    state.pending_stop_server_confirm = true;
    let local_pop2 = ChromeLayout::compute(PlatformChrome::MacOs, 1200.0, 800.0, &state);
    let pop2 = local_pop2.popover.as_ref().unwrap();
    let toggle_btn2 = pop2
        .items
        .iter()
        .find(|i| i.target == HitTarget::PopoverItem(PopoverAction::ToggleRemoteServer))
        .unwrap();
    assert!(toggle_btn2.enabled);
    let (x, y) = center(toggle_btn2.rect);
    assert_eq!(
        local_pop2.hit_test(x, y),
        HitTarget::PopoverItem(PopoverAction::ToggleRemoteServer)
    );
    assert!(pop2.items.iter().any(|i| i.target == HitTarget::PopoverItem(PopoverAction::StopServerConfirm)));

    // ── Remote Settings popover: has FitRemotePty, NO StopServer, NO ToggleRemoteServer ──
    state.is_remote = true;
    state.pending_stop_server_confirm = false;
    let remote_pop = ChromeLayout::compute(PlatformChrome::MacOs, 1200.0, 800.0, &state);
    let rpop = remote_pop.popover.as_ref().unwrap();
    let fit_btn = rpop
        .items
        .iter()
        .find(|i| i.target == HitTarget::PopoverItem(PopoverAction::FitRemotePty))
        .expect("remote settings must include Fit button");
    let (x, y) = center(fit_btn.rect);
    assert_eq!(
        remote_pop.hit_test(x, y),
        HitTarget::PopoverItem(PopoverAction::FitRemotePty)
    );
    assert!(!rpop.items.iter().any(|i| matches!(
        i.target,
        HitTarget::PopoverItem(
            PopoverAction::StopServerRequest
                | PopoverAction::StopServerConfirm
                | PopoverAction::ToggleRemoteServer
        )
    )));

    // ── Abnormal exit banner & Restart hit test ──
    state.popover = PopoverKind::None;
    state.tabs[0].exit_state = TabExitState::ExitedAbnormal {
        code: 137,
        signal: Some("SIGKILL".to_string()),
    };
    let exited_layout = ChromeLayout::compute(PlatformChrome::MacOs, 1200.0, 800.0, &state);
    let banner = exited_layout.exit_banner.as_ref().expect("exit banner");
    assert!(banner.message.contains("SIGKILL"));
    assert!(banner.message.contains("137"));
    let (x, y) = center(banner.restart_button.rect);
    assert_eq!(
        exited_layout.hit_test(x, y),
        HitTarget::ExitBannerRestart("t1".to_string())
    );

    // ── Named empty workspace state & + New Tab button ──
    state.tabs.clear();
    state.active_tab_id = None;
    let empty_layout = ChromeLayout::compute(PlatformChrome::MacOs, 1200.0, 800.0, &state);
    let empty = empty_layout.empty_state.as_ref().expect("empty workspace state");
    assert!(empty.message.contains("Work"));
    let (x, y) = center(empty.new_tab_button.rect);
    assert_eq!(empty_layout.hit_test(x, y), HitTarget::EmptyStateNewTab);
}

#[test]
fn test_box_drawing_graphemes_and_version_skew_fallback() {
    // 1. Every single codepoint in U+2500..=U+259F (160 chars) + Powerline U+E0B0..=U+E0BF
    // must produce non-empty procedural quads strictly bounded inside [0, cw] x [0, ch].
    let cw = 10.0_f32;
    let ch = 20.0_f32;
    for cp in (0x2500u32..=0x259Fu32).chain(0xE0B0u32..=0xE0BFu32) {
        let c = char::from_u32(cp).unwrap();
        assert!(is_box_drawing_or_block(c) || is_powerline(c));
        let rects = box_drawing_rects(c, cw, ch)
            .unwrap_or_else(|| panic!("expected procedural rects for U+{cp:04X}"));
        assert!(
            !rects.is_empty(),
            "expected at least one rect for U+{cp:04X}"
        );
        for r in &rects {
            assert!(r.x >= 0.0 && r.y >= 0.0, "U+{cp:04X} negative coord");
            assert!(
                r.x + r.w <= cw + 0.01 && r.y + r.h <= ch + 0.01,
                "U+{cp:04X} overflowed cell bounds: {r:?}"
            );
            assert!(r.alpha > 0.0 && r.alpha <= 1.0);
        }
    }
    assert!(box_drawing_rects('A', cw, ch).is_none());

    // Shade alpha values: ░=0.25, ▒=0.50, ▓=0.75
    assert!((box_drawing_rects('\u{2591}', cw, ch).unwrap()[0].alpha - 0.25).abs() < 0.01);
    assert!((box_drawing_rects('\u{2592}', cw, ch).unwrap()[0].alpha - 0.50).abs() < 0.01);
    assert!((box_drawing_rects('\u{2593}', cw, ch).unwrap()[0].alpha - 0.75).abs() < 0.01);

    // 2. Scene builder: procedural box drawing emits bg_quads (no glyph), multi-codepoint emoji
    // preserves grapheme cluster, selection CellForeground/CellBackground works, unfocused cursor is hollow,
    // and IME preedit emits overlay quads & glyphs.
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 25,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    // Write box-drawing "┌─█▒", ZWJ emoji "👨‍💻", and underlined/struck text "XY"
    term.vt_write("┌─█▒\u{1f468}\u{200d}\u{1f4bb}\x1b[4;9;53mXY\x1b[0m".as_bytes());
    term.set_selection_viewport((6, 0), (7, 0), false).unwrap();

    let mut rs = dorat_vt::RenderState::new().unwrap();
    let render_frame = rs.update(&term).unwrap();

    let mut theme = resolve_theme_spec("Catppuccin Mocha", true, &[]);
    theme.selection_background = SelectionColor::CellForeground;
    theme.selection_foreground = SelectionColor::CellBackground;
    let palette = derive_chrome_palette(&theme);
    let chrome = ChromeLayout::compute(
        PlatformChrome::MacOs,
        1024.0,
        720.0,
        &ChromeViewState::default(),
    );

    let scene = build_scene(
        Some(&render_frame),
        chrome,
        &theme,
        &palette,
        10.0,
        20.0,
        1.0,
        false, // unfocused -> hollow cursor!
        Some("你好"),
    );

    // Box drawing / block elements must NOT appear in text glyphs.
    for g in &scene.glyphs {
        if g.grapheme.len() == 1 {
            assert!(
                !is_box_drawing_or_block(g.grapheme[0]),
                "box drawing char {:?} should be rendered as quad, not font glyph",
                g.grapheme[0]
            );
        }
    }
    assert!(
        scene.bg_quads.len() >= 6,
        "expected procedural box drawing + decoration + selection bg_quads, got {}",
        scene.bg_quads.len()
    );

    // Multi-codepoint ZWJ emoji preserved intact with cell_span == 2.
    let emoji = scene
        .glyphs
        .iter()
        .find(|g| g.grapheme.as_slice() == ['\u{1f468}', '\u{200d}', '\u{1f4bb}'])
        .expect("multi-codepoint ZWJ emoji must be preserved in GlyphRequest");
    assert_eq!(emoji.cell_span, 2);

    // Preedit "你好" rendered in overlay_glyphs.
    let preedit_chars: Vec<char> = scene
        .overlay_glyphs
        .iter()
        .filter_map(|g| (g.grapheme.len() == 1).then_some(g.grapheme[0]))
        .collect();
    assert!(preedit_chars.contains(&'你'));
    assert!(preedit_chars.contains(&'好'));

    // 3. Version skew fallback: mismatched vt_build_id -> version_skew_notice = true & prefer_snapshot = false.
    let mut skew_view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let welcome_skew = WireFrame::server_control(&ServerControl::Welcome {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: "vt-1.0.999-old-server".to_string(),
        server_version: "0.0.9".to_string(),
        server_pid: 99,
        resize_pull_scrollback: true,
        scrollback_max_bytes: 8 * 1024 * 1024,
        continuation_max_bytes: 65536,
        is_local: true,
        conpty_fallback: false,
        client_id: 1,
    })
    .unwrap();
    skew_view.handle_server_frame(welcome_skew).unwrap();
    assert!(skew_view.version_skew_notice);
    assert!(!skew_view.prefer_snapshot());

    let state = WireFrame::server_control(&ServerControl::StateSnapshot {
        workspaces: vec![make_workspace("ws1", None, &["tab1"])],
        tabs: vec![make_tab("tab1", "ws1", "Shell")],
        tab_sizes: BTreeMap::new(),
    })
    .unwrap();
    let eff = skew_view.handle_server_frame(state).unwrap();
    assert!(
        eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::AttachTab { ref tab_id, prefer_snapshot: false, .. }) if tab_id == "tab1"
        )),
        "version skew must force prefer_snapshot = false on AttachTab"
    );

    // FormatterSync fallback restores content cleanly.
    skew_view
        .handle_server_frame(WireFrame::FormatterSync {
            tab_id: "tab1".to_string(),
            sync_id: 1,
            seq: 5,
            cols: 80,
            rows: 25,
            data: Bytes::from_static(b"FALLBACK-OK"),
        })
        .unwrap();
    let rf = skew_view.active_render_frame().unwrap().unwrap();
    let first_line: String = rf.rows_data[0]
        .cells
        .iter()
        .flat_map(|c| c.grapheme.iter().copied())
        .collect();
    assert!(first_line.starts_with("FALLBACK-OK"));

    // 4. Mismatched PROTOCOL_VERSION returns hard error.
    let mut bad_view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let bad_welcome = WireFrame::server_control(&ServerControl::Welcome {
        protocol_version: PROTOCOL_VERSION + 99,
        vt_build_id: vt_build_id().to_string(),
        server_version: "9.9.9".to_string(),
        server_pid: 1,
        resize_pull_scrollback: true,
        scrollback_max_bytes: 8 * 1024 * 1024,
        continuation_max_bytes: 65536,
        is_local: true,
        conpty_fallback: false,
        client_id: 1,
    })
    .unwrap();
    let err = bad_view.handle_server_frame(bad_welcome).unwrap_err();
    assert!(matches!(
        err,
        ClientViewError::ProtocolVersionMismatch {
            expected: PROTOCOL_VERSION,
            actual
        } if actual == PROTOCOL_VERSION + 99
    ));
}

#[test]
fn test_desktop_auto_resize_inverse_mouse_key_paste_and_selection() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let welcome = WireFrame::server_control(&ServerControl::Welcome {
        protocol_version: PROTOCOL_VERSION,
        vt_build_id: vt_build_id().to_string(),
        server_version: "0.1.0".to_string(),
        server_pid: 10,
        resize_pull_scrollback: true,
        scrollback_max_bytes: 8 * 1024 * 1024,
        continuation_max_bytes: 65536,
        is_local: true,
        conpty_fallback: false,
        client_id: 2,
    })
    .unwrap();
    view.handle_server_frame(welcome).unwrap();

    let state = WireFrame::server_control(&ServerControl::StateSnapshot {
        workspaces: vec![make_workspace("w1", None, &["t1"])],
        tabs: vec![make_tab("t1", "w1", "Main")],
        tab_sizes: BTreeMap::from([(
            "t1".to_string(),
            TabGridSize {
                cols: 160,
                rows: 45,
                cell_w_px: 8,
                cell_h_px: 16,
            },
        )]),
    })
    .unwrap();
    view.handle_server_frame(state).unwrap();

    // Restore a 160x45 terminal via FormatterSync containing text + mode 9001 + mode 2004 + SGR mouse.
    view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 160,
        rows: 45,
        data: Bytes::from_static(b"hello dorat\x1b[?9001h\x1b[?2004h\x1b[?1000h\x1b[?1006h"),
    })
    .unwrap();

    // Decision 3: Focus gain on portrait 390x700 (8x16 cell) -> 80x71 with unscaled 8x16 cell_px!
    let focus_frames = view.on_focus_change(true, (390.0, 700.0), (8.0, 16.0));
    assert!(focus_frames.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::ResizeTab {
            cols: 80,
            rows: 71,
            cell_w_px: 8,
            cell_h_px: 16,
            reason: ResizeReason::DesktopFocus,
            ..
        })
    )));

    // Unfocused resize must NOT emit ResizeTab.
    let _ = view.on_focus_change(false, (800.0, 600.0), (8.0, 16.0));
    let unfocused_resize = view.on_window_resize((1200.0, 800.0), (8.0, 16.0));
    assert!(unfocused_resize.is_empty());

    // Focused window resize emits DesktopResize.
    let _ = view.on_focus_change(true, (1200.0, 800.0), (8.0, 16.0));
    let resize_frames = view.on_window_resize((1200.0, 800.0), (8.0, 16.0));
    assert!(resize_frames.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::ResizeTab {
            cols: 150,
            rows: 50,
            cell_w_px: 8,
            cell_h_px: 16,
            reason: ResizeReason::DesktopResize,
            ..
        })
    )));

    const GHOSTTY_KEY_A: i32 = 20;
    // Key encoding strictly keeps WIN32_INPUT=false even with ?9001h active.
    let key_frame = view
        .encode_key(KeyInput {
            action: KeyAction::Press,
            key: GHOSTTY_KEY_A,
            mods: Mods::default(),
            consumed_mods: Mods::default(),
            composing: false,
            utf8: "a".to_string(),
            unshifted_codepoint: 'a' as u32,
        })
        .expect("encoded key frame");
    assert_eq!(
        key_frame,
        WireFrame::PtyInput {
            tab_id: "t1".to_string(),
            data: Bytes::from_static(b"a"),
        }
    );

    // Bracketed paste mode 2004 enabled -> wraps paste!
    let paste_frame = view.encode_paste("abc").expect("paste frame");
    assert_eq!(
        paste_frame,
        WireFrame::PtyInput {
            tab_id: "t1".to_string(),
            data: Bytes::from_static(b"\x1b[200~abc\x1b[201~"),
        }
    );

    // Inverse-scaled mouse mapping: 160x45 inside 800x600 (8x16) -> scale=0.625, offset_y=75.0
    // Click in top letterbox margin (y=10) -> None!
    let margin_click = view.encode_mouse(
        MouseInput {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            mods: Mods::default(),
            x_px: 400.0,
            y_px: 10.0,
            screen_w_px: 800,
            screen_h_px: 600,
            cell_w_px: 8,
            cell_h_px: 16,
            any_button_pressed: true,
        },
        (800.0, 600.0),
        (8.0, 16.0),
    );
    assert!(margin_click.is_none(), "letterbox margin click must be ignored");

    // Click at center (400, 300) -> unscaled (640, 360) -> 0-based (80, 22) -> SGR 1-based (81, 23)!
    let center_click = view
        .encode_mouse(
            MouseInput {
                action: MouseAction::Press,
                button: Some(MouseButton::Left),
                mods: Mods::default(),
                x_px: 400.0,
                y_px: 300.0,
                screen_w_px: 800,
                screen_h_px: 600,
                cell_w_px: 8,
                cell_h_px: 16,
                any_button_pressed: true,
            },
            (800.0, 600.0),
            (8.0, 16.0),
        )
        .expect("center mouse click encoded");
    assert_eq!(
        center_click,
        WireFrame::PtyInput {
            tab_id: "t1".to_string(),
            data: Bytes::from_static(b"\x1b[<0;81;23M"),
        }
    );

    // Local selection + copy_selection()
    view.set_selection((0, 0), (10, 0), false);
    assert_eq!(view.copy_selection().as_deref(), Some("hello dorat"));
}

#[cfg(unix)]
#[test]
fn test_client_runtime_background_uds_roundtrip_and_secret_redaction() {
    use dorat_core::local_ipc_endpoint;
    use dorat_core::protocol::{read_ipc_frame, write_ipc_frame};

    // 1. Endpoint::Remote Debug strictly redacts password.
    let remote_url = normalize_remote_host("https://term.example.com", false).unwrap();
    let remote_ep = Endpoint::Remote {
        url: remote_url,
        password: "super-secret-password-999".to_string(),
    };
    let dbg_str = format!("{remote_ep:?}");
    assert!(!dbg_str.contains("super-secret"));
    assert!(dbg_str.contains("<redacted>"));

    // 2. Real local UDS server + ClientRuntime background thread integration test.
    let tmp_dir = std::env::temp_dir().join(format!(
        "dorat-client-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let sock_path = local_ipc_endpoint(&tmp_dir);
    std::fs::create_dir_all(sock_path.parent().unwrap()).unwrap();
    let config_path = tmp_dir.join("config.toml");
    std::fs::write(
        &config_path,
        "# user comment kept\nfont_size = 13\n",
    )
    .unwrap();

    let server_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let received_input = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let got_shutdown = Arc::new(AtomicUsize::new(0));
    let recv_in_clone = Arc::clone(&received_input);
    let shutdown_clone = Arc::clone(&got_shutdown);

    let sock_for_server = sock_path.clone();
    let listener = server_rt.block_on(async {
        tokio::net::UnixListener::bind(&sock_for_server).expect("bind test uds")
    });

    let server_thread = std::thread::spawn(move || {
        server_rt.block_on(async move {
            let (mut stream, _) = listener.accept().await.expect("accept client");
            let hello = read_ipc_frame(&mut stream).await.unwrap().unwrap();
            assert!(matches!(
                hello.parse_client_control().unwrap(),
                Some(ClientControl::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    client_kind: ClientKind::LocalDesktop,
                    ..
                })
            ));

            let welcome = WireFrame::server_control(&ServerControl::Welcome {
                protocol_version: PROTOCOL_VERSION,
                vt_build_id: vt_build_id().to_string(),
                server_version: "0.1.0".to_string(),
                server_pid: 1234,
                resize_pull_scrollback: true,
                scrollback_max_bytes: 8 * 1024 * 1024,
                continuation_max_bytes: 65536,
                is_local: true,
                conpty_fallback: false,
                client_id: 1,
            })
            .unwrap();
            write_ipc_frame(&mut stream, &welcome).await.unwrap();

            let state = WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws-a", Some("Alpha"), &["tab-a"])],
                tabs: vec![make_tab("tab-a", "ws-a", "Shell")],
                tab_sizes: BTreeMap::new(),
            })
            .unwrap();
            write_ipc_frame(&mut stream, &state).await.unwrap();

            write_ipc_frame(
                &mut stream,
                &WireFrame::FormatterSync {
                    tab_id: "tab-a".to_string(),
                    sync_id: 1,
                    seq: 1,
                    cols: 80,
                    rows: 25,
                    data: Bytes::from_static(b"READY> "),
                },
            )
            .await
            .unwrap();

            write_ipc_frame(
                &mut stream,
                &WireFrame::PtyOutput {
                    tab_id: "tab-a".to_string(),
                    seq: 2,
                    data: Bytes::from_static(b"ok"),
                },
            )
            .await
            .unwrap();

            while let Ok(Some(frame)) = read_ipc_frame(&mut stream).await {
                match frame {
                    WireFrame::PtyInput { data, .. } => {
                        recv_in_clone.lock().unwrap().push(data.to_vec());
                    }
                    WireFrame::ControlJson(_) => {
                        if let Ok(Some(ClientControl::ShutdownServer)) =
                            frame.parse_client_control()
                        {
                            shutdown_clone.fetch_add(1, Ordering::SeqCst);
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });
    });

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_clone = Arc::clone(&wakes);
    let runtime = ClientRuntime::spawn(
        Endpoint::Local {
            state_dir: tmp_dir.clone(),
        },
        ClientKind::LocalDesktop,
        config_path.clone(),
        Config::default(),
        Arc::new(move || {
            wakes_clone.fetch_add(1, Ordering::SeqCst);
        }),
    )
    .expect("spawn ClientRuntime");

    // Wait for background thread to connect & receive frames.
    let mut rendered_ok = false;
    for _ in 0..100 {
        if let Some(scene) =
            runtime.poll_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        {
            let chars: String = scene
                .glyphs
                .iter()
                .flat_map(|g| g.grapheme.iter().copied())
                .collect();
            if chars.contains("READY>") && chars.contains("ok") {
                rendered_ok = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(rendered_ok, "ClientRuntime did not render received terminal text");
    assert!(wakes.load(Ordering::SeqCst) > 0, "waker must have been called");

    // Idle poll_scene returns None when nothing changed.
    assert!(
        runtime
            .poll_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
            .is_none()
    );

    const GHOSTTY_KEY_X: i32 = 43;
    // Send keystroke over background UDS transport.
    runtime.send_key(KeyInput {
        action: KeyAction::Press,
        key: GHOSTTY_KEY_X,
        mods: Mods::default(),
        consumed_mods: Mods::default(),
        composing: false,
        utf8: "x".to_string(),
        unshifted_codepoint: 'x' as u32,
    });

    // Click FontSizeIncrease in settings popover -> preserves comment in config.toml + emits ConfigChanged!
    runtime.handle_hit_target(
        HitTarget::PopoverItem(PopoverAction::FontSizeIncrease),
        (1024.0, 684.0),
        (8.0, 16.0),
    );
    let updated_toml = std::fs::read_to_string(&config_path).unwrap();
    assert!(updated_toml.contains("# user comment kept"));
    assert!(updated_toml.contains("14"));
    let actions = runtime.poll_actions();
    assert!(actions.iter().any(|a| matches!(a, ClientAction::ConfigChanged(c) if (c.font_size - 14.0).abs() < 0.01)));

    // Wait briefly for keystroke delivery, then request server shutdown.
    for _ in 0..50 {
        if !received_input.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(received_input.lock().unwrap().as_slice(), &[b"x".to_vec()]);

    runtime.request_shutdown_server();

    let mut saw_quit_all = false;
    for _ in 0..100 {
        if runtime
            .poll_actions()
            .into_iter()
            .any(|a| a == ClientAction::QuitAllDone)
        {
            saw_quit_all = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_quit_all, "expected ClientAction::QuitAllDone after server shutdown");
    assert_eq!(got_shutdown.load(Ordering::SeqCst), 1);

    drop(runtime);
    server_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_remote_ws_transport_header_and_binary_frame_roundtrip() {
    use dorat_client::ClientTransport;
    use dorat_core::protocol::{decode_frame, encode_frame};
    use dorat_core::security::REMOTE_PASSWORD_HEADER;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    use tokio_tungstenite::tungstenite::protocol::Message;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let expected_pw = "very-secure-password-1234";
        let pw_for_server = expected_pw.to_string();

        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut seen_header = None;
            let ws = tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, resp: Response| {
                seen_header = req
                    .headers()
                    .get(REMOTE_PASSWORD_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                Ok(resp)
            })
            .await
            .unwrap();
            assert_eq!(seen_header.as_deref(), Some(pw_for_server.as_str()));

            let (mut sink, mut stream) = ws.split();
            let first = stream.next().await.unwrap().unwrap();
            let Message::Binary(bin) = first else {
                panic!("expected binary websocket message");
            };
            let decoded = decode_frame(&bin).unwrap();
            assert!(matches!(
                decoded.parse_client_control().unwrap(),
                Some(ClientControl::Ping { nonce: 42 })
            ));

            let pong = WireFrame::server_control(&ServerControl::Pong { nonce: 42 }).unwrap();
            sink.send(Message::Binary(encode_frame(&pong)))
                .await
                .unwrap();
            let _ = sink.send(Message::Close(None)).await;
        });

        let url = normalize_remote_host(&format!("127.0.0.1:{}", addr.port()), false).unwrap();
        let ep = Endpoint::Remote {
            url,
            password: expected_pw.to_string(),
        };
        let transport = ClientTransport::connect(&ep).await.expect("connect ws");
        assert!(transport.is_remote());
        let (mut tx, mut rx) = transport.split();

        let ping = WireFrame::client_control(&ClientControl::Ping { nonce: 42 }).unwrap();
        tx.send(&ping).await.unwrap();

        let reply = rx.recv().await.unwrap().expect("pong frame");
        assert!(matches!(
            reply.parse_server_control().unwrap(),
            Some(ServerControl::Pong { nonce: 42 })
        ));
        assert!(rx.recv().await.unwrap().is_none(), "clean EOF after WS Close");
        server_task.await.unwrap();
    });
}
